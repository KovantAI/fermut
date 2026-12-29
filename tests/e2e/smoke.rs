// ---------------------------------------------------------------------------
// Per-subcommand smoke tests.
//
// The inline unit tests exercise each subcommand's internals; `examples.rs`
// covers the two example trees. What was missing was a
// thin, PATH-free smoke over the *surface* of the CLI: that every subcommand
// parses and dispatches, that the report/history readers emit the JSON schema
// their agent consumers depend on, and that the regression gate flips the exit
// code. These need neither pytest nor ty (they read fixtures on disk), so they
// run in plain `cargo test` with no `#[ignore]`.
// ---------------------------------------------------------------------------

use std::path::PathBuf;

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;

use crate::common::*;

#[test]
fn next_rejects_all_with_limit() {
    // `--all` and `--limit` are mutually exclusive; clap rejects the combo
    // before any report is read.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("next")
        .arg("nonexistent.json")
        .arg("--all")
        .arg("--limit")
        .arg("3")
        .assert()
        .failure()
        .stderr(contains("cannot be used with"));
}

#[test]
fn next_rejects_zero_limit() {
    // `--limit 0` is meaningless ("the zero best targets"); rejected before
    // the report is read, so a missing path is fine.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("next")
        .arg("nonexistent.json")
        .arg("--limit")
        .arg("0")
        .assert()
        .code(3) // runtime error, not a gate verdict
        .stderr(contains("--limit must be at least 1"));
}

#[test]
fn next_rejects_max_tokens_with_human_format() {
    // `--max-tokens` budgets the JSON output; pairing it with `--format human`
    // is rejected before the report is read.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("next")
        .arg("nonexistent.json")
        .arg("--max-tokens")
        .arg("500")
        .arg("--format")
        .arg("human")
        .assert()
        .failure()
        .stderr(contains("--max-tokens applies to JSON output only"));
}

/// Minimal report: one killed mutant (for the score denominator) plus two
/// boundary-shift survivors on adjacent lines in the same file — one cluster
/// of size 2. No coverage-skip outcome, so `coverage_selected` is false.
const NEXT_REPORT: &str = r#"{
  "outcomes": [
    { "status": "killed",
      "mutant": { "id": "a.py@10:boundary-shift:k", "file": "a.py",
        "operator": "boundary-shift", "range": [10, 12],
        "original": ">=", "replacement": ">", "line": 5 } },
    { "status": "survived",
      "mutant": { "id": "a.py@40:boundary-shift:s1", "file": "a.py",
        "operator": "boundary-shift", "range": [40, 42],
        "original": ">=", "replacement": ">", "line": 10 } },
    { "status": "survived",
      "mutant": { "id": "a.py@60:boundary-shift:s2", "file": "a.py",
        "operator": "boundary-shift", "range": [60, 62],
        "original": "<=", "replacement": "<", "line": 11 } }
  ]
}"#;

#[test]
fn next_ranks_cluster_from_report() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("report.json");
    std::fs::write(&report, NEXT_REPORT).unwrap();

    Command::cargo_bin("fermut")
        .unwrap()
        .arg("next")
        .arg(&report)
        .arg("--all")
        .assert()
        .success() // `next` exits 0 even with survivors
        .stdout(contains("\"rank\": 1"))
        .stdout(contains("\"cluster_size\": 2"))
        .stdout(contains("\"ease\": \"high\""))
        // two survivors share the cluster → one sibling on the representative
        .stdout(contains("\"sibling_ids\""))
        .stdout(contains("a.py@60:boundary-shift:s2"))
        // no coverage-skip outcome in the report → flag false in JSON
        .stdout(contains("\"coverage_selected\": false"));
}

/// Every subcommand name accepted by the top-level parser. Guards against a
/// variant that compiles but panics on dispatch, and — because the list is
/// spelled out — a subcommand removed or renamed without updating this test.
const SUBCOMMANDS: &[&str] = &[
    "run",
    "list",
    "mcp",
    "completions",
    "init",
    "trend",
    "score",
    "dashboard",
    "doctor",
    "baseline",
    "clean",
    "install-skills",
    "coverage",
    "merge",
    "pr-comment",
    "migrate",
    "show",
    "next",
    "explain",
    "autofix",
    "suggest",
];

#[test]
fn every_subcommand_prints_help() {
    for cmd in SUBCOMMANDS {
        Command::cargo_bin("fermut")
            .unwrap()
            .arg(cmd)
            .arg("--help")
            .assert()
            .success()
            .stdout(contains("Usage: fermut"))
            .stdout(contains(*cmd));
    }
}

#[test]
fn unknown_subcommand_is_rejected() {
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("frobnicate")
        .assert()
        .failure()
        .stderr(contains("unrecognized subcommand"));
}

#[test]
fn completions_emit_scripts_for_each_shell() {
    // Each shell backend must produce a non-empty script with its signature
    // marker, so a broken clap_complete wiring can't ship a blank file.
    for (shell, marker) in [
        ("zsh", "#compdef fermut"),
        ("bash", "_fermut"),
        ("fish", "complete"),
    ] {
        Command::cargo_bin("fermut")
            .unwrap()
            .arg("completions")
            .arg(shell)
            .assert()
            .success()
            .stdout(contains(marker));
    }
}

#[test]
fn show_lists_survivors_and_score() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("report.json");
    std::fs::write(&report, NEXT_REPORT).unwrap();

    // Default view: survivors only, plus the summary/score footer.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("show")
        .arg(&report)
        .assert()
        .success()
        .stdout(contains("SURVIVED"))
        .stdout(contains("score:"));
}

#[test]
fn explain_requires_a_target() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("report.json");
    std::fs::write(&report, NEXT_REPORT).unwrap();

    // `explain` needs a mutant id to explain; a lone report path is not one.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("explain")
        .arg(&report)
        .assert()
        .failure()
        .stderr(contains("missing mutant selector"));
}

#[test]
fn explain_emits_hint_and_skeleton_for_target() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("report.json");
    std::fs::write(&report, NEXT_REPORT).unwrap();

    // Source file `a.py` doesn't exist beside the report, so context is
    // degraded — but the operator hint and pytest skeleton are derived from
    // the mutant alone and must still render.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("explain")
        .arg(&report)
        .arg("a.py@40:boundary-shift:s1")
        .assert()
        .success()
        .stdout(contains("boundary-shift"))
        .stdout(contains("hint"))
        .stdout(contains("suggested test skeleton"));
}

/// `fermut run` on the sample with `extra` args, writing a JSON report to `out`.
fn sample_run(sample: &std::path::Path, out: &std::path::Path, extra: &[&str]) {
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(sample.join("src"))
        .arg("--tests")
        .arg(sample.join("tests"))
        .args([
            "--no-ty-filter",
            "--no-cache",
            "--no-history",
            "--fail-under",
            "0",
        ])
        .arg("--json")
        .arg(out)
        .args(extra)
        .assert()
        .success();
}

/// `mutant id -> status` from a JSON report.
fn statuses(report: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(report).unwrap()).unwrap();
    json["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            (
                o["mutant"]["id"].as_str().unwrap().to_string(),
                o["status"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn leftover_wave_completes_a_sweep_a_shard_ran_out_of_time_on() {
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let p = |name: &str| tmp.path().join(name);

    sample_run(&sample, &p("full.json"), &[]);
    // Shard 1 hits its budget before testing anything.
    sample_run(
        &sample,
        &p("s1.json"),
        &["--shard", "1/2", "--max-time", "0"],
    );
    sample_run(&sample, &p("s2.json"), &["--shard", "2/2"]);

    let merge = |inputs: &[&str], extra: &[&str]| {
        let mut cmd = Command::cargo_bin("fermut").unwrap();
        cmd.arg("merge");
        for i in inputs {
            cmd.arg(p(i));
        }
        cmd.args(extra);
        cmd.assert()
    };
    merge(&["s1.json", "s2.json"], &["--require-complete"])
        .failure()
        .stderr(contains("never tested"));
    merge(
        &["s1.json", "s2.json"],
        &["--json", p("merged.json").to_str().unwrap()],
    )
    .success();

    let merged = p("merged.json");
    sample_run(
        &sample,
        &p("wave2.json"),
        &["--mutants-from", merged.to_str().unwrap()],
    );
    merge(
        &["merged.json", "wave2.json"],
        &[
            "--require-complete",
            "--json",
            p("final.json").to_str().unwrap(),
        ],
    )
    .success();

    assert_eq!(statuses(&p("final.json")), statuses(&p("full.json")));
}

/// `fermut run` on the sample with history and `.fermut/last.json` on (no
/// `--json`), `extra` args appended; returns the assert for its exit code.
fn sample_rerun(sample: &std::path::Path, extra: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(sample.join("src"))
        .arg("--tests")
        .arg(sample.join("tests"))
        .args(["--no-ty-filter", "--fail-under", "0"])
        .args(extra)
        .assert()
}

fn history_lines(sample: &std::path::Path) -> usize {
    std::fs::read_to_string(sample.join(".fermut/history.jsonl"))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn rerun_mutant_flips_its_verdict_and_keeps_the_rest_of_last_json() {
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let last = sample.join(".fermut/last.json");

    sample_rerun(&sample, &[]).success();
    let before = statuses(&last);
    let history = history_lines(&sample);
    assert!(history > 0, "the full run records history");
    // `lo <= x` in `in_range`: the sample's weak test leaves it alive.
    let id = before
        .iter()
        .find(|(id, st)| *st == "survived" && id.ends_with(":boundary-shift:<=-><"))
        .map(|(id, _)| id.clone())
        .expect("an in_range boundary survivor");

    let mut tests = std::fs::read_to_string(sample.join("tests/test_calculator.py")).unwrap();
    tests.push_str(
        "\n\ndef test_in_range_bounds():\n    assert in_range(1, 1, 10) is True\n    \
         assert in_range(10, 1, 10) is True\n",
    );
    std::fs::write(sample.join("tests/test_calculator.py"), tests).unwrap();

    sample_rerun(&sample, &["--mutant", &id])
        .success()
        .stdout(contains("survived → killed"));
    let after = statuses(&last);
    assert_eq!(after.len(), before.len(), "last.json keeps every mutant");
    for (k, v) in &before {
        if *k == id {
            assert_eq!(after[k], "killed");
        } else {
            assert_eq!(&after[k], v, "{k} untouched");
        }
    }
    assert_eq!(
        history_lines(&sample),
        history,
        "a selected run records no history"
    );
}

#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn rerun_status_survived_runs_exactly_the_survivors() {
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    sample_rerun(&sample, &[]).success();
    let survivors: std::collections::BTreeSet<String> = statuses(&sample.join(".fermut/last.json"))
        .into_iter()
        .filter(|(_, st)| st == "survived")
        .map(|(id, _)| id)
        .collect();
    assert!(!survivors.is_empty());

    let out = tmp.path().join("sel.json");
    sample_rerun(
        &sample,
        &["--status", "survived", "--json", out.to_str().unwrap()],
    )
    .success();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let ran: std::collections::BTreeSet<String> = json["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["filter"] != "unselected")
        .map(|o| o["mutant"]["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ran, survivors, "--json gets this run's selection");
}

#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn rerun_repeat_flags_a_verdict_that_flips() {
    // The test only consults the counter when the assertion fails, i.e. under
    // the mutant: the first run kills it, the second lets it survive.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let counter = tmp.path().join("counter");
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write(
        "pyproject.toml",
        "[tool.fermut]\nsource_root = \"src\"\ntests = \"tests\"\n\n\
         [tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    write("src/m.py", "def f(x):\n    return x + 1\n");
    write(
        "tests/test_m.py",
        &format!(
            "import pathlib\nfrom m import f\n\nC = pathlib.Path(r\"{}\")\n\n\n\
             def flip():\n    n = int(C.read_text()) if C.exists() else 0\n    \
             C.write_text(str(n + 1))\n    return n % 2 == 1\n\n\n\
             def test_f():\n    assert f(1) == 2 or flip()\n",
            counter.display()
        ),
    );

    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(proj.join("src"))
        .arg("--tests")
        .arg(proj.join("tests"))
        .args([
            "--no-ty-filter",
            "--no-cache",
            "--mutant",
            "*:arith-op-swap:+->-",
            "--repeat",
            "2",
        ])
        .assert()
        .code(1)
        .stdout(contains("killed 1/2, survived 1/2  ← flaky"))
        .stderr(contains("changed verdict across 2 runs"));
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(proj.join(".fermut/last.json")).unwrap())
            .unwrap();
    let flipped: Vec<&serde_json::Value> = json["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["status"] == "error")
        .collect();
    assert_eq!(flipped.len(), 1, "{json:#}");
    assert_eq!(
        flipped[0]["message"],
        "verdict flipped across 2 runs: killed 1, survived 1"
    );
}

/// A project whose `test_other` fails once `marker` exists: an unrelated red
/// test (it covers no line of `f`) that only a whole-suite baseline runs.
/// Coverage is written while it is still green.
fn rerun_project_with_unrelated_red_test(tmp: &std::path::Path) -> std::path::PathBuf {
    let proj = tmp.join("proj");
    let marker = tmp.join("red");
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write(
        "pyproject.toml",
        "[tool.fermut]\nsource_root = \"src\"\ntests = \"tests\"\n\n\
         [tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    write("src/m.py", "def f(x):\n    return x + 1\n");
    write(
        "tests/test_m.py",
        "from m import f\n\n\ndef test_f():\n    assert f(1) == 2\n",
    );
    write(
        "tests/test_other.py",
        &format!(
            "import pathlib\n\n\ndef test_other():\n    \
             assert not pathlib.Path(r\"{}\").exists()\n",
            marker.display()
        ),
    );
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(&proj)
        .assert()
        .success();
    std::fs::write(&marker, "").unwrap();
    proj
}

fn rerun_cmd(proj: &std::path::Path, extra: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(proj.join("src"))
        .arg("--tests")
        .arg(proj.join("tests"))
        .args(["--no-ty-filter", "--no-cache", "--fail-under", "0"])
        .args(extra)
        .assert()
}

#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn rerun_mutant_baseline_runs_only_its_covering_tests() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = rerun_project_with_unrelated_red_test(tmp.path());
    // The whole suite is red: a full run refuses to start.
    rerun_cmd(&proj, &[])
        .code(3)
        .stderr(contains("baseline test suite is not green"));
    // The selected mutant's baseline runs only test_f, which is green.
    rerun_cmd(&proj, &["--mutant", "*:arith-op-swap:+->-"])
        .success()
        .stderr(contains(
            "baseline runs only the tests covering the selected mutants",
        ))
        .stdout(contains("killed: 1"));
}

#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn rerun_keep_mirror_leaves_the_copy_and_logs_the_command() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = rerun_project_with_unrelated_red_test(tmp.path());
    rerun_cmd(&proj, &["--keep-mirror"])
        .code(2)
        .stderr(contains("--mutant"));
    let out = rerun_cmd(
        &proj,
        &["--mutant", "*:arith-op-swap:+->-", "--keep-mirror"],
    )
    .success()
    .stderr(contains("test command for"))
    .stderr(contains("PYTHONHASHSEED="));
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    let kept: Vec<std::path::PathBuf> = stderr
        .lines()
        .filter_map(|l| l.strip_prefix("kept mirror: "))
        .map(std::path::PathBuf::from)
        .collect();
    assert!(!kept.is_empty(), "{stderr}");
    for dir in &kept {
        assert!(dir.join("project/src/m.py").is_file(), "{}", dir.display());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn merge_combines_reports() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("report.json");
    std::fs::write(&report, NEXT_REPORT).unwrap();

    // Merging a report with itself doubles the outcome count; the merged JSON
    // carries a `summary` with the combined total.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("merge")
        .arg(&report)
        .arg(&report)
        .assert()
        .success()
        .stdout(contains("\"summary\""))
        .stdout(contains("\"total\""));
}

/// Two comparable history entries (same `config_hash`, same branch) where the
/// score drops 80% → 60%. The regression is real, not a config/scope artifact,
/// so `score` and the gate must both see it.
const HISTORY_REGRESSION: &str = concat!(
    r#"{"v":1,"timestamp":"2026-09-01T00:00:00Z","mutation_score":80.0,"killed":8,"survived":2,"timed_out":0,"skipped":0,"errored":0,"total":10,"config_hash":"abc","git_branch":"main","survivor_ids":["a.py@1:x:s"]}"#,
    "\n",
    r#"{"v":1,"timestamp":"2026-09-02T00:00:00Z","mutation_score":60.0,"killed":6,"survived":4,"timed_out":0,"skipped":0,"errored":0,"total":10,"config_hash":"abc","git_branch":"main","survivor_ids":["a.py@1:x:s","a.py@2:x:s","b.py@3:x:s"]}"#,
    "\n",
);

/// Write `HISTORY_REGRESSION` into a fresh project tree's `.fermut/history.jsonl`
/// and return the tempdir (kept alive by the caller) plus the project path.
fn history_regression_project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(project.join(".fermut")).unwrap();
    std::fs::write(
        project.join(".fermut").join("history.jsonl"),
        HISTORY_REGRESSION,
    )
    .unwrap();
    (dir, project)
}

#[test]
fn score_json_reports_regression_signal() {
    let (_tmp, project) = history_regression_project();

    // JSON is the default; the agent reward signal must expose the delta, the
    // new-survivor set, and the `regressed` flag. `score` reports without
    // gating, so exit 0 even on a drop.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("score")
        .arg(&project)
        .assert()
        .success()
        .stdout(contains("\"delta\": -20.0"))
        .stdout(contains("\"regressed\": true"))
        .stdout(contains("\"new_survivors\""))
        .stdout(contains("b.py@3:x:s"));
}

#[test]
fn score_gate_fails_on_regression() {
    let (_tmp, project) = history_regression_project();

    // The 20-pt drop exceeds a 5-pt tolerance → the gate flips the exit code.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("score")
        .arg(&project)
        .arg("--fail-on-regression")
        .arg("5")
        .assert()
        .failure();
}

#[test]
fn score_gate_passes_within_tolerance() {
    let (_tmp, project) = history_regression_project();

    // A 25-pt tolerance absorbs the 20-pt drop → gate stays green.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("score")
        .arg(&project)
        .arg("--fail-on-regression")
        .arg("25")
        .assert()
        .success();
}

#[test]
fn trend_renders_history_table() {
    let (_tmp, project) = history_regression_project();

    Command::cargo_bin("fermut")
        .unwrap()
        .arg("trend")
        .arg(&project)
        .assert()
        .success()
        .stdout(contains("2 entries"))
        .stdout(contains("80.0%"))
        .stdout(contains("60.0%"))
        .stdout(contains("-20.0"));
}

#[test]
fn clean_removes_cache_but_keeps_history() {
    let (_tmp, project) = history_regression_project();
    let cache = project.join(".fermut").join("cache.json");
    std::fs::write(&cache, "{}").unwrap();

    Command::cargo_bin("fermut")
        .unwrap()
        .arg("clean")
        .arg(&project)
        .assert()
        .success()
        .stdout(contains("removed"));

    assert!(!cache.exists(), "clean must remove the result cache");
    assert!(
        project.join(".fermut").join("history.jsonl").exists(),
        "clean must preserve the history log"
    );
}

#[test]
fn install_skills_writes_bundled_skill_into_cwd() {
    let dir = tempfile::tempdir().unwrap();

    Command::cargo_bin("fermut")
        .unwrap()
        .current_dir(dir.path())
        .arg("install-skills")
        .assert()
        .success()
        .stdout(contains("fermut-mutation-testing: installed"));

    let skill_md = dir
        .path()
        .join(".claude/skills/fermut-mutation-testing/SKILL.md");
    assert!(
        std::fs::read_to_string(&skill_md)
            .unwrap()
            .starts_with("---\nname: fermut-mutation-testing\n"),
        "install-skills must write the bundled SKILL.md"
    );
}

#[test]
fn init_writes_config_for_detected_layout() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    std::fs::write(
        project.join("pyproject.toml"),
        "[project]\nname = \"demo\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::create_dir_all(project.join("tests")).unwrap();

    Command::cargo_bin("fermut")
        .unwrap()
        .arg("init")
        .arg(project)
        .assert()
        .success()
        .stdout(contains("wrote"));

    assert!(
        project.join("fermut.toml").exists(),
        "init must write fermut.toml"
    );
}

#[test]
fn migrate_translates_mutmut_config() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    std::fs::write(
        project.join("pyproject.toml"),
        "[project]\nname = \"demo\"\n",
    )
    .unwrap();
    std::fs::write(
        project.join("setup.cfg"),
        "[mutmut]\npaths_to_mutate=src/\n",
    )
    .unwrap();

    Command::cargo_bin("fermut")
        .unwrap()
        .arg("migrate")
        .arg("mutmut")
        .arg(project)
        .assert()
        .success()
        .stdout(contains("source: mutmut"));

    assert!(
        project.join("fermut.toml").exists(),
        "migrate must write a starter fermut.toml"
    );
}

#[test]
fn doctor_reports_a_summary() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    std::fs::write(
        project.join("pyproject.toml"),
        "[project]\nname = \"demo\"\n",
    )
    .unwrap();

    // Doctor's exit code depends on which tools happen to be on PATH in the
    // test environment, so assert only on the stable diagnostic surface: it
    // runs the checks and prints a summary line.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("doctor")
        .arg(project)
        .assert()
        .stdout(contains("summary:"));
}

#[test]
fn doctor_json_and_bug_report_print_to_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    std::fs::write(
        project.join("pyproject.toml"),
        "[project]\nname = \"demo\"\n",
    )
    .unwrap();

    // Exit code depends on the tools on PATH; the JSON shape does not.
    let out = Command::cargo_bin("fermut")
        .unwrap()
        .args(["doctor", "--format", "json"])
        .arg(project)
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["summary"]["fail"].is_u64(), "{v}");

    Command::cargo_bin("fermut")
        .unwrap()
        .arg("bug-report")
        .arg(project)
        .assert()
        .success()
        .stdout(contains("# fermut bug report"));
}

#[test]
fn dashboard_writes_self_contained_html() {
    let (_tmp, project) = history_regression_project();
    let out = project.join("dash.html");

    Command::cargo_bin("fermut")
        .unwrap()
        .arg("dashboard")
        .arg(&project)
        .arg("--output")
        .arg(&out)
        .assert()
        .success();

    let html = std::fs::read_to_string(&out).expect("dashboard HTML written");
    assert!(html.contains("<html"), "output must be an HTML document");
    // Self-contained: no external asset references.
    assert!(
        !html.contains("<script src="),
        "dashboard must not pull external scripts"
    );
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn coverage_output_flag_receives_the_data() {
    // `--output` used to set only where fermut purged and fingerprinted: pytest
    // still wrote `<project>/.coverage`, clobbering it and leaving the output
    // path empty. A relative path is the sharp case, since pytest runs from
    // the project root and fermut from its own cwd.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let out_rel = PathBuf::from("out/cov.db");
    std::fs::create_dir_all(tmp.path().join("out")).unwrap();
    let out = tmp.path().join(&out_rel);
    let contexts = || -> i64 {
        rusqlite::Connection::open(&out)
            .unwrap()
            .query_row("SELECT count(*) FROM context", [], |r| r.get(0))
            .unwrap()
    };
    let coverage = |tmp: &std::path::Path| {
        Command::cargo_bin("fermut")
            .unwrap()
            .current_dir(tmp)
            .arg("coverage")
            .arg(&sample)
            .arg("--output")
            .arg(&out_rel)
            .assert()
            .success()
    };

    coverage(tmp.path());
    assert!(contexts() > 1, "full build must land in --output");
    assert!(
        !sample.join(".coverage").exists(),
        "full build must not write the project's default .coverage"
    );

    // Incremental: append and purge must hit the same --output file.
    std::fs::write(
        sample.join("tests/test_extra.py"),
        "from src.calculator import add\n\n\ndef test_extra():\n    assert add(1, 1) == 2\n",
    )
    .unwrap();
    coverage(tmp.path()).stderr(contains("re-ran 1 test file(s)"));
    let conn = rusqlite::Connection::open(&out).unwrap();
    let extra: i64 = conn
        .query_row(
            "SELECT count(*) FROM context WHERE context LIKE '%test_extra%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(extra > 0, "incremental re-run must append into --output");
    assert!(!sample.join(".coverage").exists());
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn coverage_credits_a_line_to_every_test_that_runs_it() {
    // From Python 3.14 coverage.py defaults to core=sysmon, which keeps only
    // the first test per line: the tests below, which run `add` after the
    // sample's own tests, would own no lines and never be selected for its
    // mutants. `fermut coverage` must pick a
    // core that records both. (Passes trivially before 3.14; CI runs it on
    // 3.14 too.)
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    for name in ["one", "two"] {
        std::fs::write(
            sample.join(format!("tests/test_shared_{name}.py")),
            format!(
                "from src.calculator import add\n\n\ndef test_shared_{name}():\n    \
                 assert add(2, 3) == 5\n"
            ),
        )
        .unwrap();
    }
    let coverage = |core: Option<&str>| {
        let mut cmd = Command::cargo_bin("fermut").unwrap();
        cmd.arg("coverage").arg(&sample).arg("--full");
        match core {
            Some(c) => cmd.env("COVERAGE_CORE", c),
            None => cmd.env_remove("COVERAGE_CORE"),
        };
        cmd.assert().success()
    };
    let owns_lines = |test: &str| -> bool {
        rusqlite::Connection::open(sample.join(".coverage"))
            .unwrap()
            .query_row(
                "SELECT count(*) FROM line_bits JOIN context ON context.id = line_bits.context_id \
                 WHERE context.context LIKE ?1",
                [format!("%::{test}|run")],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            > 0
    };

    coverage(None).stderr(contains("COVERAGE_CORE=sysmon").not());
    for test in ["test_shared_one", "test_shared_two"] {
        // Each runs `add`, as earlier sample tests do: no lines means only the
        // first test to run a line was credited with it.
        assert!(owns_lines(test), "{test} has no lines");
    }

    // An explicit choice is the user's: kept, and warned about.
    coverage(Some("sysmon")).stderr(contains("COVERAGE_CORE=sysmon records only the first test"));
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn coverage_refresh_prunes_deleted_source_file() {
    // Issue #117: an incremental `fermut coverage` must drop a deleted source
    // file's rows from `.coverage`, not leave them for `coverage report` to
    // trip over (`couldnt-parse`) forever.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    std::fs::write(
        sample.join("src/helper.py"),
        "def triple(x):\n    return x * 3\n",
    )
    .unwrap();
    std::fs::write(
        sample.join("tests/test_helper.py"),
        "from src.helper import triple\n\n\ndef test_triple():\n    assert triple(2) == 6\n",
    )
    .unwrap();
    let coverage = sample.join(".coverage");
    let recorded = || -> Vec<String> {
        let conn = rusqlite::Connection::open(&coverage).unwrap();
        let mut stmt = conn.prepare("SELECT path FROM file").unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect()
    };

    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(&sample)
        .assert()
        .success();
    assert!(
        recorded().iter().any(|p| p.ends_with("helper.py")),
        "full build must record helper.py: {:?}",
        recorded()
    );

    std::fs::remove_file(sample.join("src/helper.py")).unwrap();
    std::fs::remove_file(sample.join("tests/test_helper.py")).unwrap();
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(&sample)
        .assert()
        .success()
        .stderr(contains("dropped 1 removed source file(s)"));

    let after = recorded();
    assert!(
        !after.iter().any(|p| p.ends_with("helper.py")),
        "deleted helper.py must leave the DB: {after:?}"
    );
    assert!(
        after.iter().any(|p| p.ends_with("calculator.py")),
        "live calculator.py must stay: {after:?}"
    );

    // Baseline advanced → the next refresh is a no-op.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(&sample)
        .assert()
        .success()
        .stderr(contains("up to date"));
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn coverage_refresh_replaces_data_driven_ids_of_an_unchanged_test() {
    // A parametrize id built from data files changes while the test file
    // doesn't. The fingerprints see nothing, so the old id stayed in the DB and
    // selecting it made pytest exit 4 (`not found`): the mutant scored `error`.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let cases = sample.join("tests/cases");
    std::fs::create_dir_all(&cases).unwrap();
    std::fs::write(cases.join("alpha.txt"), "").unwrap();
    std::fs::write(
        sample.join("tests/test_cases.py"),
        "import pathlib\n\nimport pytest\n\nfrom src.calculator import add\n\n\
         CASES = sorted(p.stem for p in (pathlib.Path(__file__).parent / 'cases').glob('*.txt'))\n\n\n\
         @pytest.mark.parametrize('name', CASES)\n\
         def test_case(name):\n    assert add(1, 1) == 2\n",
    )
    .unwrap();
    let ids = || -> Vec<String> {
        let conn = rusqlite::Connection::open(sample.join(".coverage")).unwrap();
        let mut stmt = conn
            .prepare("SELECT context FROM context WHERE context LIKE '%test_case[%'")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect()
    };
    let coverage = || {
        Command::cargo_bin("fermut")
            .unwrap()
            .arg("coverage")
            .arg(&sample)
            .assert()
            .success()
    };

    coverage();
    assert_eq!(ids(), ["tests/test_cases.py::test_case[alpha]|run"]);

    std::fs::rename(cases.join("alpha.txt"), cases.join("beta.txt")).unwrap();
    coverage().stderr(contains("ids pytest no longer collects"));
    assert_eq!(ids(), ["tests/test_cases.py::test_case[beta]|run"]);

    coverage().stderr(contains("up to date"));
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn coverage_refresh_rebuilds_import_time_lines_of_changed_source() {
    // Import-time lines live under `<test module>|collect` (or the shared `""`
    // context for imports outside collection), which `--cov-append` unions.
    // Shifting a source's lines must not leave its old line numbers marked
    // executed: the count of import-time lines stays the same.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let coverage = sample.join(".coverage");
    let import_time_lines = || -> u32 {
        let conn = rusqlite::Connection::open(&coverage).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT lb.numbits FROM line_bits lb \
                 JOIN context c ON c.id = lb.context_id \
                 JOIN file f ON f.id = lb.file_id \
                 WHERE (c.context = '' OR c.context LIKE '%|collect') \
                 AND f.path LIKE '%calculator.py'",
            )
            .unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)).unwrap();
        // Union per line: two contexts may both have run the same line.
        let mut lines = std::collections::BTreeSet::new();
        for bits in rows {
            for (i, b) in bits.unwrap().iter().enumerate() {
                for bit in 0..8 {
                    if b & (1 << bit) != 0 {
                        lines.insert(i * 8 + bit);
                    }
                }
            }
        }
        lines.len() as u32
    };
    let refresh = || {
        Command::cargo_bin("fermut")
            .unwrap()
            .arg("coverage")
            .arg(&sample)
            .assert()
            .success();
    };

    refresh();
    let before = import_time_lines();
    assert!(before > 0, "full build must record import-time lines");

    let calc = sample.join("src/calculator.py");
    let src = std::fs::read_to_string(&calc).unwrap();
    std::fs::write(&calc, format!("{}{src}", "\n".repeat(30))).unwrap();
    refresh();

    assert_eq!(
        import_time_lines(),
        before,
        "shifted source must not keep its pre-change import-time lines"
    );
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn kill_sets_feed_subsume_only_dominators_and_hom() {
    // The dominator pipeline end to end: record kill-sets, derive the
    // dominator store, then a `--only-dominators` run must infer some kills
    // and every audited inferred kill must reproduce (exit 0, or the run fails).
    // `hom` reads the
    // same kill-sets.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let coverage = sample.join(".coverage");
    let kill_sets = sample.join("kill-sets.jsonl");
    let fermut = || {
        let mut c = Command::cargo_bin("fermut").unwrap();
        c.current_dir(&sample);
        c
    };
    let run = |extra: &[&str]| {
        let mut c = fermut();
        c.arg("run")
            .arg(sample.join("src"))
            .arg("--tests")
            .arg(sample.join("tests"))
            .arg("--coverage")
            .arg(&coverage)
            .args(["--no-ty-filter", "--no-cache", "--no-history"])
            .args(["--fail-under", "0"])
            .args(extra);
        c
    };

    fermut().arg("coverage").arg(&sample).assert().success();
    run(&["--record-kill-sets", kill_sets.to_str().unwrap()])
        .assert()
        .success();
    assert!(kill_sets.exists(), "kill-sets JSONL written");
    let hashes = kill_sets.with_extension("jsonl.tests.json");
    let hashes = std::fs::read_to_string(hashes).expect("test hashes written");
    assert!(hashes.contains("\"tests/test_"), "{hashes}");

    fermut()
        .arg("subsume")
        .arg(&kill_sets)
        .args(["--format", "json"])
        .assert()
        .success()
        .stdout(contains("\"records\""));
    assert!(sample.join(".fermut").join("dominators.json").exists());

    let report = sample.join("report.json");
    run(&[
        "--only-dominators",
        "--audit-inferred",
        "1.0",
        "--json",
        report.to_str().unwrap(),
    ])
    .assert()
    .success();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    let inferred = json["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["status"] == "killed" && !o["inferred_from"].is_null())
        .count();
    assert!(inferred > 0, "some kills must be inferred: {json:#}");

    // Default (schemata where available), spawn-only, and rstest's schema.
    for extra in [&[][..], &["--no-schemata"], &["--runner", "rstest"]] {
        let hom_out = sample.join("hom.jsonl");
        let _ = std::fs::remove_file(&hom_out);
        fermut()
            .arg("hom")
            .arg(sample.join("src"))
            .arg("--tests")
            .arg(sample.join("tests"))
            .arg("--coverage")
            .arg(&coverage)
            .arg("--kill-sets")
            .arg(&kill_sets)
            .arg("--out")
            .arg(&hom_out)
            .args(["--max-pairs", "5"])
            .args(extra)
            .assert()
            .success();
        let rows = std::fs::read_to_string(&hom_out).unwrap();
        assert!(rows.lines().count() > 0, "{extra:?}: hom results written");
    }
}

/// Write an executable fake `gh` into `dir` that logs its argv + stdin to
/// `dir/gh.log` and answers the comment lookup with `lookup_reply`.
#[cfg(unix)]
fn fake_gh(dir: &std::path::Path, lookup_reply: &str) {
    use std::os::unix::fs::PermissionsExt;
    let log = dir.join("gh.log");
    let script = format!(
        "#!/bin/sh\necho \"ARGS $*\" >> '{log}'\n\
         case \"$*\" in\n  *--paginate*) printf '{lookup_reply}' ;;\n  \
         *-*input*|*--body-file*) cat >> '{log}' ;;\nesac\nexit 0\n",
        log = log.display()
    );
    let gh = dir.join("gh");
    std::fs::write(&gh, script).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn pr_comment_updates_existing_or_creates_new() {
    let tmp = tempfile::tempdir().unwrap();
    let md = tmp.path().join("report.md");
    std::fs::write(&md, "# report \"quoted\"\n").unwrap();
    let path = format!(
        "{}:{}",
        tmp.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let pr_comment = || {
        let mut c = Command::cargo_bin("fermut").unwrap();
        c.env("PATH", &path)
            .arg("pr-comment")
            .arg("--markdown")
            .arg(&md)
            .args(["--repo", "o/r", "--marker", "<!-- m -->"]);
        c
    };
    let log = tmp.path().join("gh.log");

    // An existing marker comment is PATCHed in place, payload on stdin.
    fake_gh(tmp.path(), "\\n77\\n");
    pr_comment()
        .args(["--pr", "5"])
        .assert()
        .success()
        .stdout(contains("updated comment 77 on o/r#5"));
    let got = std::fs::read_to_string(&log).unwrap();
    assert!(got.contains("repos/o/r/issues/5/comments"), "{got}");
    assert!(got.contains("PATCH repos/o/r/issues/comments/77"), "{got}");
    assert!(
        got.contains(r#"{"body":"<!-- m -->\n# report \"quoted\"\n"}"#),
        "{got}"
    );

    // No match: a fresh comment, PR number inferred from $GITHUB_REF.
    std::fs::remove_file(&log).unwrap();
    fake_gh(tmp.path(), "");
    pr_comment()
        .env_remove("PR_NUMBER")
        .env("GITHUB_REF", "refs/pull/9/merge")
        .assert()
        .success()
        .stdout(contains("created new comment on o/r#9"));
    let got = std::fs::read_to_string(&log).unwrap();
    assert!(
        got.contains("pr comment 9 --repo o/r --body-file -"),
        "{got}"
    );
    assert!(got.contains("<!-- m -->\n# report"), "{got}");

    // Dry run touches nothing.
    std::fs::remove_file(&log).unwrap();
    pr_comment()
        .args(["--pr", "1", "--dry-run"])
        .assert()
        .success()
        .stdout(contains("marker : <!-- m -->"));
    assert!(!log.exists());

    // Unresolvable PR number is an error.
    pr_comment()
        .env_remove("PR_NUMBER")
        .env_remove("GITHUB_REF")
        .assert()
        .failure()
        .stderr(contains("--pr not given"));
}

#[cfg(unix)]
#[test]
fn pr_comment_surfaces_env_and_gh_failures() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let md = tmp.path().join("report.md");
    // Larger than a pipe buffer (64 KiB): a failing `gh` that exits without
    // reading stdin always breaks the pipe, so the EPIPE path is exercised
    // deterministically instead of racing.
    std::fs::write(&md, format!("# report\n{}", "x".repeat(256 * 1024))).unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    // `gh` that fails (stderr "nope") on any argv containing `fail_on`.
    let gh = |fail_on: &str, lookup_reply: &str| {
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n  *'{fail_on}'*) echo nope >&2; exit 1 ;;\n  \
             *--paginate*) printf '{lookup_reply}' ;;\n  *) cat >/dev/null ;;\nesac\nexit 0\n"
        );
        std::fs::write(bin.join("gh"), script).unwrap();
        std::fs::set_permissions(bin.join("gh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let run = |args: &[&str]| {
        let mut c = Command::cargo_bin("fermut").unwrap();
        c.env("PATH", &bin)
            .env_remove("GITHUB_REPOSITORY")
            .env_remove("GITHUB_REF")
            .env_remove("PR_NUMBER")
            .arg("pr-comment")
            .arg("--markdown")
            .arg(&md)
            .args(args);
        c
    };

    run(&["--pr", "1"])
        .assert()
        .failure()
        .stderr(contains("--repo not given and $GITHUB_REPOSITORY not set"));
    run(&["--repo", "o/r"])
        .env("PR_NUMBER", "abc")
        .assert()
        .failure()
        .stderr(contains("PR_NUMBER=abc is not a number"));
    // Repo from $GITHUB_REPOSITORY, PR from $PR_NUMBER; no `gh` on PATH yet.
    run(&[])
        .env("GITHUB_REPOSITORY", "o/r")
        .env("PR_NUMBER", "3")
        .assert()
        .failure()
        .stderr(contains("`gh` not found on PATH"));

    let ok = ["--repo", "o/r", "--pr", "3"];
    gh("--version", "");
    run(&ok)
        .assert()
        .failure()
        .stderr(contains("`gh --version` exited"));
    gh("--paginate", "");
    run(&ok).assert().failure().stderr(contains(
        "`gh api repos/o/r/issues/3/comments` failed: nope",
    ));
    gh("PATCH", "77");
    run(&ok)
        .assert()
        .failure()
        .stderr(contains("patching comment 77 failed: nope"));
    gh("pr comment", "");
    run(&ok)
        .assert()
        .failure()
        .stderr(contains("creating comment on o/r#3 failed: nope"));
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn autofix_reverts_a_test_that_does_not_kill_and_explain_llm_caches() {
    // FERMUT_LLM_MOCK's canned test is `assert True`: it cannot kill the
    // survivor, so autofix must report `still-survives` and revert the file.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let report = sample.join("report.json");
    Command::cargo_bin("fermut")
        .unwrap()
        .current_dir(&sample)
        .arg("run")
        .arg(sample.join("src"))
        .arg("--tests")
        .arg(sample.join("tests"))
        .args(["--no-ty-filter", "--no-cache", "--no-history"])
        .args(["--fail-under", "0", "--json"])
        .arg(&report)
        .assert()
        .success();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    let survivor = json["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["status"] == "survived")
        .expect("sample leaves a survivor")["mutant"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let test_file = sample.join("tests").join("test_calculator.py");
    let before = std::fs::read_to_string(&test_file).unwrap();
    let out = Command::cargo_bin("fermut")
        .unwrap()
        .current_dir(&sample)
        .env("FERMUT_LLM_MOCK", "1")
        .arg("autofix")
        .arg(&report)
        .arg(&survivor)
        .arg("--path")
        .arg(sample.join("src"))
        .arg("--tests")
        .arg(sample.join("tests"))
        .arg("--out")
        .arg(&test_file)
        .args(["--no-cache", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let fix: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(fix["fixed"], 0, "{fix:#}");
    assert_eq!(fix["entries"][0]["outcome"], "still-survives", "{fix:#}");
    assert_eq!(fix["entries"][0]["kept"], false);
    assert_eq!(std::fs::read_to_string(&test_file).unwrap(), before);

    // `explain --llm`: the first call populates the cache, the second hits it.
    let cache = sample.join("llm-cache.json");
    let explain = || {
        let mut c = Command::cargo_bin("fermut").unwrap();
        c.current_dir(&sample)
            .env("FERMUT_LLM_MOCK", "1")
            .arg("explain")
            .arg(&report)
            .arg(&survivor)
            .arg("--llm")
            .arg("--cache-path")
            .arg(&cache)
            .args(["--format", "json"]);
        c
    };
    explain()
        .assert()
        .success()
        .stdout(contains("\"cached\": false"));
    assert!(cache.exists(), "llm cache written");
    explain()
        .assert()
        .success()
        .stdout(contains("\"cached\": true"))
        .stdout(contains("def test_mock_generated"));
    // A cache miss with no key and no mock fails with setup guidance.
    explain()
        .env_remove("FERMUT_LLM_MOCK")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("FERMUT_ANTHROPIC_API_KEY")
        .arg("--no-cache")
        .assert()
        .failure()
        .stderr(contains("ANTHROPIC_API_KEY is not set"));
}

// `fermut mcp` keeps the JSON-RPC stream on the real stdout and points the
// process's stdout at stderr, so stdout carries exactly one line per response.
#[test]
fn mcp_answers_initialize_on_stdout() {
    let out = Command::cargo_bin("fermut")
        .unwrap()
        .arg("mcp")
        .write_stdin(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
            "\n\n",
            "not json\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"no/such"}"#,
            "\n",
        ))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    // Blank line and notification get no reply; garbage gets a null-id parse
    // error; an unknown method gets an error tied to its id.
    let stdout = String::from_utf8(out).unwrap();
    let msgs: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(msgs.len(), 3, "stdout: {stdout}");
    assert_eq!(msgs[0]["id"], 1);
    assert_eq!(msgs[0]["result"]["serverInfo"]["name"], "fermut");
    assert_eq!(msgs[1]["id"], serde_json::Value::Null);
    assert_eq!(msgs[1]["error"]["code"], -32700);
    assert_eq!(msgs[2]["id"], 2);
    assert_eq!(msgs[2]["error"]["code"], -32601);
}

// A zero `--max-time` budget skips every mutant: the run is partial, so the
// regression gate says it was not evaluated, and the scoreless note explains
// the empty score instead of passing it off as 100%.
#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn exhausted_time_budget_skips_regression_gate_and_notes_no_score() {
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    Command::cargo_bin("fermut")
        .unwrap()
        .current_dir(&sample)
        .arg("run")
        .arg(sample.join("src"))
        .arg("--tests")
        .arg(sample.join("tests"))
        .arg("--no-ty-filter")
        .arg("--no-cache")
        .arg("--history-path")
        .arg(tmp.path().join("history.jsonl"))
        .args(["--max-time", "0", "--fail-on-regression", "5"])
        .assert()
        .success()
        .stderr(contains("--fail-on-regression skipped"))
        .stderr(contains("--max-time budget expired before any mutant ran"));
}

// `--gradual`: a run out of budget leaves mutants untested; the next one tests
// them, and with everything cached the budget re-runs the old verdicts.
#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn gradual_runs_fill_the_gaps_then_recheck_old_verdicts() {
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let run = |name: &str, max_time: &str| {
        let out = tmp.path().join(name);
        let assert = Command::cargo_bin("fermut")
            .unwrap()
            .current_dir(&sample)
            .arg("run")
            .arg(sample.join("src"))
            .arg("--tests")
            .arg(sample.join("tests"))
            .args(["--no-ty-filter", "--no-history", "--no-fail", "--gradual"])
            .args(["--max-time", max_time])
            .arg("--json")
            .arg(&out)
            .assert()
            .success();
        let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
        (statuses(&out), stderr)
    };
    let (none, _) = run("0.json", "0");
    assert!(none.values().all(|s| s == "skipped"), "{none:?}");
    let (all, stderr) = run("1.json", "600");
    assert!(all.values().any(|s| s == "killed"), "{all:?}");
    assert!(!stderr.contains("cached verdicts;"), "{stderr}");
    // Entries are dated in whole seconds; an older run's must be older.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (again, stderr) = run("2.json", "600");
    assert_eq!(all, again);
    assert!(stderr.contains("cached verdicts; 0 changed"), "{stderr}");

    // `cache report` gives the same verdicts without running anything.
    let report = |gates: &[&str]| {
        let out = tmp.path().join("acc.json");
        let assert = Command::cargo_bin("fermut")
            .unwrap()
            .current_dir(&sample)
            .args(["cache", "report"])
            .arg(sample.join("src"))
            .arg("--tests")
            .arg(sample.join("tests"))
            .arg("--no-ty-filter")
            .args(gates)
            .arg("--json")
            .arg(&out)
            .assert();
        (statuses(&out), assert)
    };
    let (accumulated, done) = report(&["--max-pending", "0"]);
    done.success();
    assert_eq!(accumulated, all);

    std::fs::remove_file(sample.join(".fermut/cache.json")).unwrap();
    let (pending, done) = report(&["--max-pending", "50"]);
    done.code(1);
    assert!(pending.values().all(|s| s == "skipped"), "{pending:?}");
}

// A stale auto-discovered `.coverage` (no fingerprint sidecar, older than the
// sources) is dropped, and the run says so again after the summary so a slow,
// low-scoring run explains itself.
#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn stale_auto_discovered_coverage_is_noted_after_the_summary() {
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let db = sample.join(".coverage");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("CREATE TABLE coverage_schema (version integer)", [])
        .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&db)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000))
        .unwrap();
    Command::cargo_bin("fermut")
        .unwrap()
        .current_dir(&sample)
        .arg("run")
        .arg(sample.join("src"))
        .arg("--tests")
        .arg(sample.join("tests"))
        .arg("--no-ty-filter")
        .arg("--no-cache")
        .arg("--no-history")
        .arg("--fail-under")
        .arg("0")
        .assert()
        .success()
        .stderr(contains("note: this run ignored stale coverage"));
}

#[test]
fn badge_and_ledger_read_the_default_report() {
    let tmp = tempfile::tempdir().unwrap();
    Command::cargo_bin("fermut")
        .unwrap()
        .current_dir(tmp.path())
        .args(["badge", "--score", "91"])
        .assert()
        .success()
        .stdout(contains("brightgreen"));
    // No `.fermut/last.json` here: both fail naming the default report.
    Command::cargo_bin("fermut")
        .unwrap()
        .current_dir(tmp.path())
        .arg("badge")
        .assert()
        .failure()
        .stderr(contains("last.json"));
    Command::cargo_bin("fermut")
        .unwrap()
        .current_dir(tmp.path())
        .args(["ledger", "add", "1", "--kind", "accepted", "--reason", "r"])
        .assert()
        .failure()
        .stderr(contains("last.json"));
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn hook(sub: &str, stdin: String, env: &[(&str, &str)]) -> String {
    let mut c = Command::cargo_bin("fermut").unwrap();
    c.args(["hook", sub]).write_stdin(stdin);
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.assert().success().get_output().stdout.clone();
    String::from_utf8(out).unwrap()
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn stop_hook_blocks_on_survivors_in_changed_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    git(&sample, &["init", "-q"]);
    let stdin = serde_json::json!({ "cwd": sample }).to_string();
    let on = [("FERMUT_STOP_HOOK", "1")];

    // No Python change since HEAD: silent, no run.
    git(&sample, &["add", "-A"]);
    git(&sample, &["commit", "-qm", "init"]);
    assert_eq!(hook("claude-stop", stdin.clone(), &on), "");

    // Rewrite the weakly-tested `in_range`: its boundary mutants survive.
    let src = sample.join("src/calculator.py");
    let text = std::fs::read_to_string(&src).unwrap();
    std::fs::write(
        &src,
        text.replace("return lo <= x <= hi", "return lo <= x and x <= hi"),
    )
    .unwrap();
    let out = hook("claude-stop", stdin, &on);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["decision"], "block", "{out}");
    assert!(
        v["reason"].as_str().unwrap().contains("src/calculator.py:"),
        "{out}"
    );
}

#[test]
fn stop_hook_reports_a_failed_run() {
    // A changed .py with no project to run: the run fails, the hook says so.
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q"]);
    std::fs::write(tmp.path().join("a.py"), "x = 1\n").unwrap();
    let stdin = serde_json::json!({ "cwd": tmp.path() }).to_string();
    let out = hook(
        "claude-stop",
        stdin,
        &[
            ("FERMUT_STOP_HOOK", "true"),
            ("FERMUT_STOP_HOOK_MAX_TIME", "5"),
        ],
    );
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert!(
        v["systemMessage"].as_str().unwrap().contains("failed"),
        "{out}"
    );
    // Off by default.
    let stdin = serde_json::json!({ "cwd": tmp.path() }).to_string();
    assert_eq!(hook("claude-stop", stdin, &[]), "");
}

#[test]
fn pre_tool_hook_asks_unless_turned_off() {
    let stdin = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": { "command": "fermut ledger add k" },
    })
    .to_string();
    let out = hook("claude-pre-tool", stdin.clone(), &[]);
    assert!(out.contains("\"permissionDecision\":\"ask\""), "{out}");
    assert_eq!(hook("claude-pre-tool", stdin, &[("FERMUT_GUARD", "0")]), "");
}

#[test]
fn session_start_hook_falls_back_to_the_working_dir() {
    // No `cwd` in the input and no history in the working dir: silent.
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::cargo_bin("fermut")
        .unwrap()
        .current_dir(tmp.path())
        .args(["hook", "claude-session-start"])
        .write_stdin("{}")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert!(out.is_empty());
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn cache_stats_why_and_prune_predict_the_next_run() {
    // #132: edit one test after a run. `cache stats`/`why` must predict the
    // next run's killer hits, survivor delta and misses; editing the source
    // orphans the old mutant's entries, which `prune` drops.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    let fermut = |args: &[&str]| {
        let out = Command::cargo_bin("fermut")
            .unwrap()
            .current_dir(proj)
            .args(args)
            .assert()
            .success();
        String::from_utf8(out.get_output().stdout.clone()).unwrap()
    };
    write(
        "pyproject.toml",
        "[project]\nname = \"m\"\nversion = \"0\"\n",
    );
    write("pkg/__init__.py", "def lt(a, b):\n    return a < b\n");
    let tests = "from pkg import lt\n\n\ndef test_lt():\n    assert lt(1, 2)\n\n\ndef test_lt2():\n    assert not lt(2, 1)\n";
    write("tests/test_m.py", tests);
    fermut(&["coverage", "pkg"]);
    fermut(&[
        "run",
        "pkg",
        "--no-ty-filter",
        "--no-history",
        "--fail-under",
        "0",
    ]);
    let stats = fermut(&[
        "cache",
        "stats",
        "pkg",
        "--no-ty-filter",
        "--format",
        "json",
    ]);
    let v: serde_json::Value = serde_json::from_str(&stats).unwrap();
    assert_eq!(v["by_lookup"]["hit"], v["mutants"], "{stats}");

    write(
        "tests/test_m.py",
        &tests.replace("lt(1, 2)\n", "lt(1, 2)\n    assert lt(0, 2)\n"),
    );
    let stats = fermut(&[
        "cache",
        "stats",
        "pkg",
        "--no-ty-filter",
        "--format",
        "json",
    ]);
    let v: serde_json::Value = serde_json::from_str(&stats).unwrap();
    assert_eq!(v["by_lookup"]["survivor_delta"], 1, "{stats}");
    assert!(v["by_lookup"]["killer_hit"].as_u64() > Some(0), "{stats}");
    assert_eq!(
        v["miss_causes"]["killer_changed"], v["by_lookup"]["miss"],
        "{stats}"
    );
    let why = fermut(&["cache", "why", "boundary-shift", "pkg", "--no-ty-filter"]);
    assert!(
        why.contains("survivor_delta (cached survived): re-runs 1 of 2"),
        "{why}"
    );

    write("pkg/__init__.py", "def lt(a, b):\n    return a <= b\n");
    let pruned = fermut(&["cache", "prune", "pkg", "--no-ty-filter"]);
    assert!(pruned.contains("pruned"), "{pruned}");
    let stats = fermut(&[
        "cache",
        "stats",
        "pkg",
        "--no-ty-filter",
        "--format",
        "json",
    ]);
    let v: serde_json::Value = serde_json::from_str(&stats).unwrap();
    assert_eq!(
        (v["orphans"].as_u64(), v["entries"].as_u64()),
        (Some(0), Some(0)),
        "{stats}"
    );
}

#[test]
fn list_mutates_every_configured_source_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for d in ["src", "lib", "tools"] {
        std::fs::create_dir(root.join(d)).unwrap();
        std::fs::write(
            root.join(d).join(format!("{d}_mod.py")),
            "def f(x):\n    return x + 1\n",
        )
        .unwrap();
    }
    std::fs::write(
        root.join("fermut.toml"),
        "source_root = [\"src\", \"lib\"]\n",
    )
    .unwrap();
    Command::cargo_bin("fermut")
        .unwrap()
        .args(["list", "--no-ty-filter"])
        .current_dir(root)
        .assert()
        .success()
        .stdout(contains("src_mod.py").and(contains("lib_mod.py")))
        .stdout(contains("tools_mod.py").not())
        .stdout(contains("estimate").not());
    // Nothing has run here yet.
    Command::cargo_bin("fermut")
        .unwrap()
        .args(["list", "--no-ty-filter", "--estimate"])
        .current_dir(root)
        .assert()
        .success()
        .stdout(contains("no time estimate"));
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn several_tests_paths_all_run_and_all_count_for_coverage() {
    // `add` is only tested in `tests/`, `sub` only in `integration/`: dropping
    // either path leaves survivors.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write("pyproject.toml", "[project]\nname = \"x\"\n");
    write(
        "fermut.toml",
        "source_root = \"src\"\ntests = [\"tests\", \"integration\"]\nty_filter = false\n",
    );
    write(
        "src/calc.py",
        "def add(a, b):\n    return a + b\n\n\ndef sub(a, b):\n    return a - b\n",
    );
    write(
        "tests/test_add.py",
        "from calc import add\n\n\ndef test_add():\n    assert add(2, 3) == 5\n",
    );
    let sub_test = "from calc import sub\n\n\ndef test_sub():\n    assert sub(5, 3) == 2\n";
    write("integration/test_sub.py", sub_test);
    let fermut = |args: &[&str]| {
        let mut cmd = Command::cargo_bin("fermut").unwrap();
        cmd.args(args)
            .current_dir(root)
            .env("PYTHONPATH", root.join("src"));
        cmd.assert().success()
    };
    let survivors = |extra: &[&str]| -> usize {
        fermut(
            &[
                &["run", "--no-cache", "--no-fail", "--json", "out.json"],
                extra,
            ]
            .concat(),
        );
        let raw = std::fs::read_to_string(root.join("out.json")).unwrap();
        let report: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(report["summary"]["killed"].as_u64().unwrap() > 0, "{raw}");
        report["summary"]["survived"].as_u64().unwrap() as usize
    };
    assert_eq!(survivors(&["--no-coverage"]), 0);
    assert_eq!(survivors(&["--no-coverage", "--no-schemata"]), 0);
    assert!(survivors(&["--no-coverage", "--tests", "tests"]) > 0);

    fermut(&["coverage"]);
    assert_eq!(survivors(&[]), 0);
    // A change under the second path is noticed and re-measured alone.
    write(
        "integration/test_sub.py",
        &format!("{sub_test}\n# edited\n"),
    );
    fermut(&["coverage"])
        .stderr(contains("integration/test_sub.py").and(contains("test_add.py").not()));
    assert_eq!(survivors(&[]), 0);
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn coverage_applies_the_configured_pytest_args() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    let config = |args: &str| {
        write(
            "fermut.toml",
            &format!("source_root = \"src\"\ntests = \"tests\"\nty_filter = false\npytest_args = [{args}]\n"),
        );
    };
    write("pyproject.toml", "[project]\nname = \"x\"\n");
    write("src/calc.py", "def add(a, b):\n    return a + b\n");
    let test = "from calc import add\n\n\ndef test_add():\n    assert add(2, 3) == 5\n";
    write("tests/test_add.py", test);
    // Running it leaves a trace.
    let ran = root.join("slow-ran");
    let slow = format!(
        "from calc import add\n\n\ndef test_slow():\n    open({:?}, \"w\").close()\n    assert add(1, 1) == 2\n",
        ran.display().to_string()
    );
    write("tests/slow/test_slow.py", &slow);
    let fermut = |args: &[&str]| {
        let mut cmd = Command::cargo_bin("fermut").unwrap();
        cmd.args(args)
            .current_dir(root)
            .env("PYTHONPATH", root.join("src"));
        cmd.assert().success()
    };

    config("\"--ignore=tests/slow\", \"--no-cov\"");
    fermut(&["coverage"]);
    assert!(!ran.exists(), "the full measurement ran an ignored test");
    // An edit there must not bring it in through the re-run list.
    write("tests/slow/test_slow.py", &format!("{slow}\n# edited\n"));
    fermut(&["coverage"]);
    fermut(&["coverage"]).stderr(contains("up to date"));
    write("tests/slow/test_slow.py", &slow);
    fermut(&["run", "--no-fail"]);
    assert!(!ran.exists(), "a refresh ran an ignored test");

    // The run's timings are found under the listed mutants' keys.
    fermut(&["list", "--estimate", "--jobs", "2"]).stdout(
        contains("of test time with 2 worker(s)")
            .and(contains("timed by earlier runs"))
            .and(contains("\n0 of ").not()),
    );

    // `run` notices that the args changed: no test file did.
    config("\"--no-cov\"");
    fermut(&["run", "--no-fail"]).stderr(contains("`pytest_args` changed in the config"));
    assert!(ran.exists());
    fermut(&["coverage"]).stderr(contains("up to date"));
    // The flag replaces the config's list.
    std::fs::remove_file(&ran).unwrap();
    fermut(&["coverage", "--full", "--pytest-arg=--ignore=tests/slow"]);
    assert!(!ran.exists());
}
