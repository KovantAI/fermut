//! The two example trees: run/list/schemata/coverage behaviour end to end.

use std::path::PathBuf;

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;

use crate::common::*;

#[test]
fn list_emits_mutations() {
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("list")
        .arg(sample_path().join("src"))
        .assert()
        .success()
        .stdout(contains("arith-op-swap"))
        .stdout(contains("boundary-shift"));
}

// FERMUT_NO_CONFIG=1 skips config discovery: a broken fermut.toml that
// fails the plain run is never read.
#[test]
fn no_config_env_skips_broken_fermut_toml() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("fermut.toml"), "not = [valid toml").unwrap();
    std::fs::write(tmp.path().join("m.py"), "def f(a):\n    return a + 1\n").unwrap();
    let list = || {
        let mut c = Command::cargo_bin("fermut").unwrap();
        c.arg("list").arg(tmp.path());
        c
    };
    list().env_remove("FERMUT_NO_CONFIG").assert().failure();
    list()
        .env("FERMUT_NO_CONFIG", " Yes ")
        .assert()
        .success()
        .stdout(contains("arith-op-swap"));
}

// `--config` replaces the search: it beats a nearer fermut.toml and
// FERMUT_NO_CONFIG, and its paths are relative to its own directory.
#[test]
fn config_flag_names_the_config_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in ["src", "ci"] {
        std::fs::create_dir(root.join(dir)).unwrap();
    }
    let write = |f: &str, body: &str| std::fs::write(root.join(f), body).unwrap();
    write("pyproject.toml", "[project]\nname = \"x\"\n");
    write("fermut.toml", "not = [valid toml");
    write("src/m.py", "def f(a):\n    return a + 1 > 2\n");
    write(
        "ci/pr.toml",
        "source_root = \"../src\"\nops = [\"arith-op-swap\"]\n",
    );
    let fermut = |args: &[&str]| {
        let mut c = Command::cargo_bin("fermut").unwrap();
        c.current_dir(root)
            .env_remove("FERMUT_NO_CONFIG")
            .args(args);
        c
    };
    let only_arith = |mut c: Command| {
        c.assert()
            .success()
            .stdout(contains("arith-op-swap"))
            .stdout(contains("boundary-shift").not());
    };
    only_arith(fermut(&["list", "--config", "ci/pr.toml"]));
    only_arith(fermut(&["--config", "ci/pr.toml", "list"]));

    // Globs still match from the project root, not only from `ci/`.
    write("src/skipped.py", "def g(a):\n    return a - 1\n");
    for (key, name) in [("exclude", "src/skipped.py"), ("include", "src/m.py")] {
        let body = format!("source_root = \"../src\"\n{key} = [\"{name}\"]\n");
        write("ci/globs.toml", &body);
        fermut(&["list", "--config", "ci/globs.toml"])
            .assert()
            .success()
            .stdout(contains("m.py"))
            .stdout(contains("skipped.py").not());
    }
    std::fs::remove_file(root.join("src/skipped.py")).unwrap();

    let mut no_config = fermut(&["list", "--config", "ci/pr.toml"]);
    no_config.env("FERMUT_NO_CONFIG", "1");
    only_arith(no_config);

    // A typo stops commands that never look at the config, too.
    fermut(&["score", "--config", "ci/typo.toml"])
        .assert()
        .code(3)
        .stderr(contains("ci/typo.toml"));

    // `migrate --config` still names the file to translate.
    write("mut.cfg", "[mutmut]\npaths_to_mutate = src\n");
    fermut(&["migrate", "mutmut", "--dry-run", "--config", "mut.cfg"])
        .assert()
        .success();
}

// `fermut hom` refuses up front without coverage or with the unittest runner.
#[test]
fn hom_rejects_missing_coverage_and_unittest_runner() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("m.py"), "def f(a):\n    return a + 1\n").unwrap();
    let cov = tmp.path().join("coverage.json");
    std::fs::write(
        &cov,
        r#"{"files": {"m.py": {"contexts": {"2": ["t.py::test_f|run"]}}}}"#,
    )
    .unwrap();
    let hom = |args: &[&str]| {
        let mut c = Command::cargo_bin("fermut").unwrap();
        c.env("FERMUT_NO_CONFIG", "1")
            .arg("hom")
            .arg(tmp.path())
            .args(["--kill-sets", "k.jsonl"])
            .args(args);
        c
    };
    hom(&[])
        .assert()
        .failure()
        .stderr(contains("needs per-test coverage"));
    hom(&["--runner", "unittest", "--coverage", cov.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(contains("supports the pytest/rstest runner only"));
}

#[test]
fn list_emits_mutations_monorepo() {
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("list")
        .arg(monorepo_path().join("packages"))
        .assert()
        .success()
        .stdout(contains("arith-op-swap"))
        .stdout(contains("boundary-shift"))
        .stdout(contains("pkg_a"))
        .stdout(contains("pkg_b"));
}

#[test]
#[ignore = "requires pytest + ty on PATH; enable once env is set up"]
fn run_finds_known_survivor() {
    // `run` writes `.fermut/` (cache, history) into the project; use a throwaway
    // copy so nothing lands in the checked-in sample or races a sibling test.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(sample.join("src"))
        .arg("--tests")
        .arg(sample.join("tests"))
        .arg("--no-ty-filter")
        .assert()
        .code(1) // survivors → gate failed
        .stdout(contains("SURVIVED"));
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn smart_order_builds_sidecar_and_keeps_verdict() {
    // Two runs: the first learns which tests kill mutants and writes
    // `.fermut/kill-order.json`; the second reads it to order tests. The
    // mutation result must be identical across both — ordering only changes
    // *which test runs first*, never the kill/survive verdict.
    //
    // Smart ordering only ever reorders *coverage-selected* tests, so the
    // feature is a no-op without per-test coverage: with the whole-tests-dir
    // sweep there is nothing to reorder and the sidecar is never written.
    // So we generate a per-test `.coverage` first and feed it to `run`. The
    // sample's `test_add`/`test_add_commutes` pair covers `add`'s mutated line
    // twice — the >1-test case the capture path needs.
    //
    // This test WRITES learned artifacts (`.coverage`, `.fermut/kill-order.json`)
    // beside the project, so run it against a throwaway copy of the sample rather
    // than the checked-in tree — otherwise those files linger as untracked and
    // could race a sibling e2e reading the same sample under `cargo test`'s
    // parallelism. The tempdir (and everything under it) is removed on drop, on
    // the happy path and on any panic below.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);

    let src = sample.join("src");
    let tests = sample.join("tests");
    // Kill-order sidecar lands at the project root's `.fermut/`.
    let sidecar = sample.join(".fermut").join("kill-order.json");
    let coverage = sample.join(".coverage");

    // Build the per-test coverage database (pytest-cov contexts).
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(&sample)
        .assert()
        .success();
    assert!(
        coverage.exists(),
        "coverage step must write the .coverage database at {}",
        coverage.display()
    );

    let run = || {
        Command::cargo_bin("fermut")
            .unwrap()
            .arg("run")
            .arg(&src)
            .arg("--tests")
            .arg(&tests)
            .arg("--coverage")
            .arg(&coverage)
            .arg("--no-ty-filter")
            .arg("--no-cache") // isolate ordering from cache reuse
            // Smart ordering is on by default (timeout or not); pass the flag
            // explicitly to pin the behavior this test exercises even if the
            // default ever changes.
            .arg("--smart-order")
            .assert()
            .failure() // survivors → exit 1
            .stdout(contains("SURVIVED"));
    };

    run(); // builds the sidecar from learned kills
    assert!(
        sidecar.exists(),
        "first run must write the kill-order sidecar at {}",
        sidecar.display()
    );

    // The verdict-invariance check above passes even if ordering is a silent
    // no-op: a killer node id that pytest's `-rfE` summary reports differently
    // from the coverage-selected id would never match in `order()`, so the
    // sidecar would grow but never reorder — and the score wouldn't budge. Guard
    // that link directly: the recorded killer must be a real, `::`-formed test
    // id whose file resolves under the sample, i.e. exactly the shape a
    // coverage-selected id has and `order()` can lift. If pytest ever normalizes
    // ids differently from what we pass as positionals, this assertion trips.
    //
    // Sidecar shape: `{ file : { operator : { nodeid : [kills, last] } } }`.
    let raw = std::fs::read_to_string(&sidecar).expect("sidecar readable");
    let ko: serde_json::Value = serde_json::from_str(&raw).expect("sidecar is valid JSON");
    let mut recorded = 0usize;
    for (_file, ops) in ko.as_object().expect("top level is a map") {
        for (_op, nodeids) in ops.as_object().expect("operator level is a map") {
            for (nodeid, tally) in nodeids.as_object().expect("nodeid level is a map") {
                recorded += 1;
                assert!(
                    tally[0].as_u64().is_some_and(|c| c >= 1),
                    "kill count for {nodeid:?} must be >= 1, got {tally}"
                );
                // A well-formed pytest nodeid is `path::test`. A bare path (a
                // collection error) or a whitespace-truncated id would fail here.
                let (path_part, func_part) = nodeid.split_once("::").unwrap_or_else(|| {
                    panic!("recorded killer {nodeid:?} is not a `path::test` node id")
                });
                assert!(
                    !func_part.is_empty(),
                    "recorded killer {nodeid:?} has an empty test part"
                );
                // The path the id resolves to must exist under the sample tree.
                // A normalized-away id (wrong prefix, absolute rewrite) wouldn't.
                assert!(
                    sample.join(path_part).exists(),
                    "recorded killer {nodeid:?} resolves to {path_part:?}, which does not \
                     exist under the sample — pytest reported an id we can't match",
                );
            }
        }
    }
    assert!(
        recorded >= 1,
        "smart ordering must have learned at least one killer into the sidecar"
    );

    run(); // reads the sidecar to order; same verdict

    // Artifacts live under `tmp`, removed when the tempdir drops.
}

#[test]
#[ignore = "requires rstest (pytest-compatible drop-in) + ty on PATH; enable once env is set up"]
fn run_finds_known_survivor_with_rstest() {
    // `rstest` shares the pytest runner, so the same weak `in_range` boundary
    // test must leave a survivor — proving the `--runner rstest` path drives
    // the sample suite identically to `--runner pytest`.
    //
    // `run` writes `.fermut/` into the project; use a throwaway copy so nothing
    // lands in the checked-in sample or races a sibling test.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(sample.join("src"))
        .arg("--tests")
        .arg(sample.join("tests"))
        .arg("--runner")
        .arg("rstest")
        .arg("--no-ty-filter")
        .assert()
        .failure() // survivors → exit 1
        .stdout(contains("SURVIVED"));
}

#[test]
#[cfg(unix)]
#[ignore = "requires rstest on PATH; enable once env is set up"]
fn schemata_under_rstest_gives_the_same_verdicts_as_a_normal_run() {
    // The template runs the suite on rstest's vendored pytest (rstest doesn't
    // install pytest), forked per mutant; verdicts must match rstest's own.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let run = |mode: &str| {
        let out = Command::cargo_bin("fermut")
            .unwrap()
            .args(["run", "--runner", "rstest", "--no-ty-filter", "--no-cache"])
            .args(["--no-history", "--fail-under", "0", "--jobs", "2", mode])
            .arg(sample.join("src"))
            .arg("--tests")
            .arg(sample.join("tests"))
            .env("RUST_LOG", "info")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let score = stdout.lines().find(|l| l.contains("score:")).unwrap();
        (
            score.to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };
    let (normal, _) = run("--no-schemata");
    let (schemata, log) = run("--schemata");
    assert_eq!(schemata, normal);
    let served: u32 = log
        .lines()
        .find(|l| l.contains("mutants run from the schema"))
        .and_then(|l| l.split("schemata: ").nth(1))
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no schemata summary in:\n{log}"));
    assert!(served > 0, "no mutant was run from the schema:\n{log}");
}

#[test]
#[cfg(unix)]
#[ignore = "requires python on PATH"]
fn schemata_under_unittest_gives_the_same_verdicts_as_a_normal_run() {
    // The template runs `unittest discover` once and forks the whole suite,
    // failfast, per mutant. The shapes: class and module fixtures (a kill in
    // setUpClass has no test to confirm against, so it goes to the spawn
    // path), subTest, expectedFailure, a hang, a module-level mutant (outside
    // the schema), and an untested function.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write("pyproject.toml", "[project]\nname = \"x\"\n");
    write("pkg/__init__.py", "");
    write(
        "pkg/m.py",
        "LIMIT = 3\n\n\n\
         def add(a, b):\n    return a + b\n\n\n\
         def unused(x):\n    return x * 2\n\n\n\
         def countdown(n):\n    while n > 0:\n        n = n - 1\n    return n\n\n\n\
         def clamp(x):\n    if x > LIMIT:\n        return LIMIT\n    return x\n",
    );
    write("tests/__init__.py", "");
    write(
        "tests/test_m.py",
        "import unittest\n\nfrom pkg.m import LIMIT, add, clamp, countdown\n\n\n\
         def setUpModule():\n    assert LIMIT == 3\n\n\n\
         def tearDownModule():\n    pass\n\n\n\
         class Fixture(unittest.TestCase):\n    @classmethod\n    def setUpClass(cls):\n        \
         cls.base = add(1, 1)\n\n    def test_base(self):\n        self.assertEqual(self.base, 2)\n\n\n\
         class T(unittest.TestCase):\n    def tearDown(self):\n        pass\n\n    \
         def test_add(self):\n        for a in range(3):\n            with self.subTest(a=a):\n                \
         self.assertEqual(add(a, 1), a + 1)\n\n    \
         @unittest.expectedFailure\n    def test_xfail(self):\n        self.assertEqual(add(2, 2), 5)\n\n    \
         def test_countdown(self):\n        self.assertEqual(countdown(3), 0)\n\n    \
         def test_clamp(self):\n        self.assertEqual(clamp(10), 3)\n        self.assertEqual(clamp(1), 1)\n",
    );
    let run = |mode: &str| {
        let report = proj.join(format!("report{mode}.json"));
        let out = Command::cargo_bin("fermut")
            .unwrap()
            .args([
                "run",
                "--runner",
                "unittest",
                "--no-ty-filter",
                "--no-cache",
            ])
            .args(["--no-history", "--fail-under", "0", "--jobs", "2"])
            .args(["--timeout", "5", mode, "--json"])
            .arg(&report)
            .arg(proj.join("pkg"))
            .arg("--tests")
            .arg(proj.join("tests"))
            .env("RUST_LOG", "info")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        let verdicts: std::collections::BTreeMap<String, String> = json["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["status"] != "skipped")
            .map(|o| {
                let id = o["mutant"]["id"].as_str().unwrap().to_string();
                (id, o["status"].as_str().unwrap().to_string())
            })
            .collect();
        (verdicts, String::from_utf8_lossy(&out.stderr).to_string())
    };
    let (normal, _) = run("--no-schemata");
    let (schemata, log) = run("--schemata");
    for status in ["killed", "survived", "timed_out"] {
        assert!(
            normal.values().any(|s| s == status),
            "no {status} mutant: {normal:#?}"
        );
    }
    assert_eq!(schemata, normal);
    let served: u32 = log
        .lines()
        .find(|l| l.contains("mutants run from the schema"))
        .and_then(|l| l.split("schemata: ").nth(1))
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no schemata summary in:\n{log}"));
    assert!(served > 0, "no mutant was run from the schema:\n{log}");
    assert!(log.contains("outside it (module"), "{log}");
    assert!(
        !log.contains("in a normal run; using"),
        "audit disagreed:\n{log}"
    );
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn import_breaking_mutant_is_killed_under_node_id_selection() {
    // A mutant that breaks a module's *import* must score as killed. With
    // coverage-driven selection fermut passes node ids, and pytest reports an
    // un-collectable module under node-id selection as exit 4 ("found no
    // collectors") — not the exit 2 it gives for a file argument. Before the
    // collection probe, every such kill was scored `error` and excluded.
    //
    // Shape (from a production repo): `check` is called at import time AND by
    // the test, so its lines carry the test's coverage context and the test is
    // selected; mutating its guard makes the import-time call raise, so the
    // selected test's module can't even be collected.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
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
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/registry.py",
        "def check(name):\n    if not name:\n        raise ValueError(\"empty name\")\n    \
         return name\n\n\nDEFAULT = check(\"default\")\n",
    );
    write(
        "tests/test_registry.py",
        "from pkg.registry import check\n\n\ndef test_check():\n    \
         assert check(\"a\") == \"a\"\n",
    );

    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(proj)
        .assert()
        .success();

    let report = proj.join("report.json");
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(proj.join("src"))
        .arg("--tests")
        .arg(proj.join("tests"))
        .arg("--coverage")
        .arg(proj.join(".coverage"))
        .arg("--no-ty-filter")
        .arg("--no-cache")
        .arg("--fail-under")
        .arg("0")
        .arg("--json")
        .arg(&report)
        .assert()
        .success();

    let raw = std::fs::read_to_string(&report).expect("report written");
    let json: serde_json::Value = serde_json::from_str(&raw).expect("report is JSON");
    let outcomes = json["outcomes"].as_array().expect("outcomes array");
    let errored: Vec<&serde_json::Value> =
        outcomes.iter().filter(|o| o["status"] == "error").collect();
    assert!(
        errored.is_empty(),
        "import-breaking mutants must not be scored as errors: {errored:#?}"
    );
    // The guard `if not name` on line 2: dropping/doubling the `not` makes the
    // import-time `check("default")` raise.
    let guard_killed = outcomes.iter().any(|o| {
        o["status"] == "killed"
            && o["mutant"]["line"] == 2
            && o["mutant"]["file"]
                .as_str()
                .is_some_and(|f| f.ends_with("registry.py"))
    });
    assert!(guard_killed, "guard mutant on line 2 must be killed: {raw}");
}

/// Run `fermut coverage` then `fermut run --json` on `proj` (plus `extra`
/// args), returning the report's `outcomes` array.
fn run_outcomes(proj: &std::path::Path, extra: &[&str]) -> Vec<serde_json::Value> {
    let report = proj.join("report.json");
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(proj.join("src"))
        .arg("--tests")
        .arg(proj.join("tests"))
        .arg("--coverage")
        .arg(proj.join(".coverage"))
        .arg("--no-ty-filter")
        .arg("--no-cache")
        .arg("--no-history")
        .arg("--fail-under")
        .arg("0")
        .arg("--json")
        .arg(&report)
        .args(extra)
        .assert()
        .success();
    let raw = std::fs::read_to_string(&report).expect("report written");
    let json: serde_json::Value = serde_json::from_str(&raw).expect("report is JSON");
    json["outcomes"].as_array().expect("outcomes array").clone()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn max_memory_kills_a_runaway_mutant() {
    // `>>` -> `<<` makes `pad` build 1 GiB instead of 1 KiB, which the loose
    // test still accepts: only the memory cap can kill it.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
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
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/m.py",
        "def pad(n):\n    return b\"x\" * (n >> 10)\n",
    );
    write(
        "tests/test_m.py",
        "from pkg.m import pad\n\n\ndef test_pad():\n    assert len(pad(1 << 20)) >= 1024\n",
    );
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(proj)
        .assert()
        .success();
    let shift = |extra: &[&str]| -> String {
        let outcomes = run_outcomes(proj, &[&["--timeout", "30"], extra].concat());
        let o = outcomes
            .iter()
            .find(|o| o["mutant"]["replacement"] == "<<")
            .unwrap_or_else(|| panic!("no >> -> << mutant: {outcomes:#?}"));
        o["status"].as_str().unwrap().to_string()
    };
    // The auto cap never drops below 2 GiB.
    assert_eq!(shift(&[]), "survived");
    assert_eq!(shift(&["--max-memory", "256M"]), "killed");
    assert_eq!(shift(&["--max-memory", "256M", "--schemata"]), "killed");
}

#[cfg(unix)]
#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
#[expect(clippy::too_many_lines, reason = "one project, compared as a whole")]
fn schemata_gives_the_same_verdicts_as_a_normal_run() {
    // `--schemata` forks a warm pytest per mutant instead of spawning one; every
    // verdict must match the spawn path. The shapes are the ones that broke the
    // spike: a decorator factory whose closure is built when the test module
    // imports (the switch must sit in the closure, not the factory), a function
    // that runs at import (must fall back to spawning: its result was stored
    // before the fork), a mutant that hangs (timeout), and `tmp_path`. Then
    // the ones that broke the real runner: a test that SIGINTs itself (trio),
    // a test auditing the module's imports (click), and a leaked file only
    // found when pytest gc-collects at session end (click, pytest >= 8.4).
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write(
        "pyproject.toml",
        "[tool.fermut]\nsource_root = \"src\"\ntests = \"tests\"\n\n\
         [tool.pytest.ini_options]\npythonpath = [\"src\"]\n\
         filterwarnings = [\"error::ResourceWarning\", \"error::pytest.PytestUnraisableExceptionWarning\"]\n",
    );
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/m.py",
        "import functools\n\n\
         REGISTRY = {}\n\n\n\
         def register(name):\n    REGISTRY[name] = len(name) * 2\n    return name\n\n\n\
         def requires(role):\n    def deco(fn):\n        @functools.wraps(fn)\n        \
         def wrapper(*a):\n            if role == \"admin\":\n                return fn(*a)\n            \
         return None\n        return wrapper\n    return deco\n\n\n\
         def add(a, b):\n    return a + b\n\n\n\
         def countdown(n):\n    while n > 0:\n        n = n - 1\n    return n\n\n\n\
         def save(path, text):\n    path.write_text(text.upper())\n    return path.read_text()\n\n\n\
         def first_line(path):\n    f = open(path)\n    cycle = [f]\n    cycle.append(cycle)\n    \
         line = f.readline()\n    closing = True\n    if closing:\n        f.close()\n    return line\n\n\n\
         MODE = \"ok\"\n\n\n\
         def mode():\n    return MODE[:2]\n\n\n\
         register(\"alpha\")\n",
    );
    // Collecting test_leak.py leaves MODE wrong until a test's teardown puts it
    // back (agent-library). A cold run of test_mode never imports it; a fork of
    // the template that collected everything does, so its test_mode fails with
    // no mutant active and every kill it reports must be confirmed.
    write(
        "tests/conftest.py",
        "import pytest\n\nimport pkg.m\n\n\n\
         @pytest.fixture(autouse=True)\ndef _restore_mode():\n    yield\n    pkg.m.MODE = \"ok\"\n",
    );
    write(
        "tests/test_leak.py",
        "import pkg.m\n\npkg.m.MODE = \"leaked\"\n\n\ndef test_nothing():\n    pass\n",
    );
    write(
        "tests/test_m.py",
        "import ast\nimport inspect\nimport signal\n\nimport pytest\n\nimport pkg.m\n\
         from pkg.m import REGISTRY, add, countdown, first_line, requires, save\n\n\n\
         @requires(\"admin\")\ndef secret():\n    return 42\n\n\n\
         def test_add():\n    assert add(2, 3) == 5\n\n\n\
         def test_secret():\n    assert secret() == 42\n\n\n\
         def test_registry():\n    assert REGISTRY == {\"alpha\": 10}\n\n\n\
         def test_countdown():\n    assert countdown(3) == 0\n\n\n\
         def test_save(tmp_path):\n    assert save(tmp_path / \"f\", \"hi\") == \"HI\"\n\n\n\
         def test_first_line(tmp_path):\n    (tmp_path / \"f\").write_text(\"a\\nb\\n\")\n    \
         assert first_line(tmp_path / \"f\") == \"a\\n\"\n\n\n\
         def test_sigint():\n    with pytest.raises(KeyboardInterrupt):\n        \
         signal.raise_signal(signal.SIGINT)\n\n\n\
         def test_mode():\n    assert pkg.m.mode() == \"ok\"\n\n\n\
         def test_imports():\n    tree = ast.parse(inspect.getsource(pkg.m))\n    \
         names = {a.name for n in ast.walk(tree) if isinstance(n, ast.Import) for a in n.names}\n    \
         assert names == {\"functools\"}\n",
    );
    // A second file covering `add`, edited below to change its mutants' scope
    // while their killer in test_m.py stays put.
    write(
        "tests/test_more.py",
        "from pkg.m import add\n\n\ndef test_add_zero():\n    assert add(0, 0) == 0\n",
    );
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(proj)
        .assert()
        .success();

    let verdicts = |extra: &[&str]| -> std::collections::BTreeMap<String, String> {
        // Pinned jobs: a schema needs 2 mutants per worker to get a template,
        // and this fixture's ~40 must clear that on a many-core runner too.
        // No `--timeout`: the default budget grows with the baseline, while a
        // flat 5 s timed out a cold pytest start on a slow CI runner.
        run_outcomes(proj, &[&["--jobs", "4"], extra].concat())
            .iter()
            .filter(|o| o["status"] != "skipped")
            .map(|o| {
                let id = o["mutant"]["id"].as_str().unwrap().to_string();
                (id, o["status"].as_str().unwrap().to_string())
            })
            .collect()
    };
    let normal = verdicts(&[]);
    let schemata = verdicts(&["--schemata"]);
    assert!(
        normal.values().any(|s| s == "timed_out"),
        "the countdown mutant must hang: {normal:#?}"
    );
    assert!(
        normal
            .iter()
            .any(|(id, s)| id.contains("True->False") && s == "killed"),
        "the leaked-file mutant must die at session end: {normal:#?}"
    );
    assert_eq!(schemata, normal);

    // Equal verdicts would also come from everything silently falling back to
    // spawning; the summary line shows the schema actually served mutants.
    let out = Command::cargo_bin("fermut")
        .unwrap()
        .args([
            "run",
            "--no-ty-filter",
            "--no-cache",
            "--no-history",
            "--fail-under",
            "0",
        ])
        .args(["--jobs", "4", "--schemata"])
        .arg(proj.join("src"))
        .arg("--tests")
        .arg(proj.join("tests"))
        .arg("--coverage")
        .arg(proj.join(".coverage"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    // "schemata: <n> mutants run from the schema, <m> run normally"
    let served: u32 = stderr
        .lines()
        .find(|l| l.contains("mutants run from the schema"))
        .and_then(|l| l.split("schemata: ").nth(1))
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no schemata summary in:\n{stderr}"));
    assert!(served > 0, "no mutant was run from the schema:\n{stderr}");
    // Survivors from the schema are spot-checked the normal way; a
    // disagreement would mean a fork made a test pass.
    assert!(
        !stderr.contains("survived in a fork but is"),
        "the survivor audit disagreed:\n{stderr}"
    );

    // Kill-sets recorded from the schema (every covering test runs, no `-x`)
    // match the spawn path's, mutant for mutant.
    let kill_sets = |extra: &[&str]| -> std::collections::BTreeMap<String, serde_json::Value> {
        let path = proj.join("kill-sets.jsonl");
        let _ = std::fs::remove_file(&path);
        run_outcomes(
            proj,
            &[
                &["--jobs", "4", "--record-kill-sets"],
                &[path.to_str().unwrap()][..],
                extra,
            ]
            .concat(),
        );
        std::fs::read_to_string(&path)
            .expect("kill-sets written")
            .lines()
            .map(|l| {
                let r: serde_json::Value = serde_json::from_str(l).unwrap();
                (
                    r["mutant_id"].as_str().unwrap().to_string(),
                    serde_json::json!([r["status"], r["kill_set"]]),
                )
            })
            .collect()
    };
    let normal_sets = kill_sets(&[]);
    assert!(!normal_sets.is_empty());
    assert_eq!(kill_sets(&["--schemata"]), normal_sets);

    // After a test edit the warm cache trusts each mutant's recorded killer;
    // its audit re-runs that killer through the schema too, under a
    // `--timeout-factor` budget, and confirms every kill.
    let cached = |extra: &[&str]| {
        let report = proj.join("cached.json");
        let out = Command::cargo_bin("fermut")
            .unwrap()
            .args(["run", "--no-ty-filter", "--no-history", "--fail-under", "0"])
            .args(["--schemata", "--timeout-factor", "3", "--json"])
            .arg(&report)
            .arg(proj.join("src"))
            .arg("--tests")
            .arg(proj.join("tests"))
            .arg("--coverage")
            .arg(proj.join(".coverage"))
            .args(extra)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        let killed = json["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["status"] == "killed")
            .map(|o| o["mutant"]["id"].as_str().unwrap().to_string())
            .collect::<std::collections::BTreeSet<_>>();
        (killed, String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (killed, _) = cached(&[]);
    let more = proj.join("tests/test_more.py");
    let edited = std::fs::read_to_string(&more).unwrap() + "\n\ndef test_noop():\n    pass\n";
    std::fs::write(&more, edited).unwrap();
    let (audited, stderr) = cached(&["--cache-audit-rate", "1"]);
    assert_eq!(audited, killed);
    // "cache: <f> full hits, <k> killer hits, <a> audited (<d> dropped), ..."
    let summary = stderr
        .lines()
        .find(|l| l.contains("killer hits,"))
        .unwrap_or_else(|| panic!("no cache summary in:\n{stderr}"));
    assert!(
        !summary.contains("killer hits, 0 audited") && summary.contains("(0 dropped)"),
        "every audited kill must reproduce through the schema: {summary}"
    );
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn select_tests_skips_mutants_outside_the_selection() {
    // `--select-tests` (what `pytest tests/test_a.py --fermut` passes): a
    // mutant only an unselected test covers is skipped as `selection`, never
    // run (so never a pytest exit 5 / `error`); a selected test still kills.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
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
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/m.py",
        "def fa(x):\n    return x + 1\n\n\ndef fb(x):\n    return x * 3\n",
    );
    write(
        "tests/test_a.py",
        "from pkg.m import fa\n\n\ndef test_fa():\n    assert fa(1) == 2\n",
    );
    write(
        "tests/test_b.py",
        "from pkg.m import fb\n\n\ndef test_fb():\n    assert fb(2) == 6\n",
    );
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(proj)
        .assert()
        .success();
    let selection = proj.join("selected.txt");
    let test_a = proj.canonicalize().unwrap().join("tests/test_a.py");
    std::fs::write(&selection, format!("{}::test_fa\n", test_a.display())).unwrap();

    // Break the unselected test after recording coverage: the baseline
    // verifies only the selection, so this must not abort the run.
    write(
        "tests/test_b.py",
        "from pkg.m import fb\n\n\ndef test_fb():\n    assert fb(2) == 7\n",
    );

    let outcomes = run_outcomes(proj, &["--select-tests", selection.to_str().unwrap()]);
    let at_line = |line: u32| -> Vec<&serde_json::Value> {
        outcomes
            .iter()
            .filter(|o| o["mutant"]["line"] == line)
            .collect()
    };
    assert!(
        outcomes.iter().all(|o| o["status"] != "error"),
        "no mutant may error: {outcomes:#?}"
    );
    let fa = at_line(2);
    assert!(
        !fa.is_empty() && fa.iter().all(|o| o["status"] == "killed"),
        "{fa:#?}"
    );
    let fb = at_line(6);
    assert!(
        !fb.is_empty()
            && fb
                .iter()
                .all(|o| o["status"] == "skipped" && o["filter"] == "selection"),
        "fb is covered only by unselected test_b: {fb:#?}"
    );
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn fully_cached_run_skips_the_baseline() {
    assert_cached_run_skips_a_red_baseline(&[]);
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn fully_cached_run_skips_the_baseline_with_a_deselection() {
    // test_b also covers fa, so fa's cached scopes were narrowed: only the
    // saved deselection reproduces them without a baseline.
    assert_cached_run_skips_a_red_baseline(&["--pytest-arg=--deselect=tests/test_b.py::test_fb"]);
}

/// #54: when every mutant is a cache hit nothing runs, so the baseline suite
/// isn't run either. A suite made red from the environment (no source or test
/// edit, so the cache still holds) proves it: the warm run succeeds with the
/// cold run's verdicts instead of aborting.
fn assert_cached_run_skips_a_red_baseline(extra: &[&str]) {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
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
    write("src/pkg/__init__.py", "");
    // The guard's boundary mutants survive: their cached verdicts are keyed
    // by every covering test, which a deselection narrows. (Kills are keyed
    // by their killer alone and would hit either way.)
    write(
        "src/pkg/m.py",
        "def fa(x):\n    if x > 100:\n        return 0\n    return x + 1\n",
    );
    write(
        "tests/test_a.py",
        "import os\n\nfrom pkg.m import fa\n\n\ndef test_fa():\n    \
         assert not os.environ.get(\"FERMUT_E2E_RED\")\n    assert fa(1) == 2\n",
    );
    write(
        "tests/test_b.py",
        "import os\n\nfrom pkg.m import fa\n\n\ndef test_fb():\n    \
         assert not os.environ.get(\"FERMUT_E2E_RED\")\n    assert fa(2) == 3\n",
    );
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(proj)
        .assert()
        .success();
    let run = |red: bool| {
        let report = proj.join("report.json");
        let mut cmd = Command::cargo_bin("fermut").unwrap();
        cmd.arg("run")
            .arg(proj.join("src"))
            .arg("--tests")
            .arg(proj.join("tests"))
            .arg("--coverage")
            .arg(proj.join(".coverage"))
            .arg("--no-ty-filter")
            .arg("--no-history")
            .arg("--fail-under")
            .arg("0")
            .arg("--json")
            .arg(&report)
            .args(extra);
        if red {
            cmd.env("FERMUT_E2E_RED", "1");
        }
        cmd.assert().success();
        let raw = std::fs::read_to_string(&report).expect("report written");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("report is JSON");
        let mut verdicts: Vec<(String, String)> = json["outcomes"]
            .as_array()
            .expect("outcomes array")
            .iter()
            .map(|o| {
                (
                    o["mutant"]["id"].as_str().unwrap().to_string(),
                    o["status"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        verdicts.sort();
        verdicts
    };
    let cold = run(false);
    assert!(cold.iter().any(|(_, s)| s == "killed"), "{cold:#?}");
    assert!(cold.iter().any(|(_, s)| s == "survived"), "{cold:#?}");
    assert_eq!(run(true), cold, "warm run must skip the red baseline");
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn systemexit_while_importing_the_package_is_a_kill() {
    // #60: flipping `if __name__ == "__main__"` runs `main()` when a test
    // module imports the package; its `sys.exit(2)` escapes collection (which
    // only catches Exception) and pytest 8+ exits 3 with INTERNALERROR, which
    // scored `error`. Through the reporter and through the `--collect-only`
    // probe (plugin off) alike, it must be a kill.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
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
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/cli.py",
        "import sys\n\n\ndef double(x):\n    return x * 2\n\n\ndef main():\n    sys.exit(2)\n\n\n\
         if __name__ == \"__main__\":\n    main()\n",
    );
    write(
        "tests/test_cli.py",
        "from pkg.cli import double\n\n\ndef test_double():\n    assert double(2) == 4\n",
    );
    for extra in [&[][..], &["--no-pytest-plugin"][..]] {
        let report = proj.join("report.json");
        Command::cargo_bin("fermut")
            .unwrap()
            .arg("run")
            .arg(proj.join("src"))
            .arg("--tests")
            .arg(proj.join("tests"))
            .args([
                "--no-coverage",
                "--no-ty-filter",
                "--no-cache",
                "--no-history",
            ])
            .args(["--fail-under", "0", "--json"])
            .arg(&report)
            .args(extra)
            .assert()
            .success();
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        let outcomes = json["outcomes"].as_array().unwrap();
        let guard = outcomes
            .iter()
            .find(|o| {
                o["mutant"]["line"] == 12
                    && o["mutant"]["replacement"]
                        .as_str()
                        .is_some_and(|r| r.starts_with("not ("))
            })
            .expect("the `not (__name__ == ...)` mutant");
        assert_eq!(guard["status"], "killed", "{extra:?}: {guard:#?}");
        assert!(
            outcomes.iter().all(|o| o["status"] != "error"),
            "{extra:?}: no exit-3 errors"
        );
    }
}

#[test]
#[cfg(unix)]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn dirs_the_app_creates_on_every_run_dont_stop_schemata() {
    // #84: flaskbb's `create_app` does `os.makedirs(instance_path,
    // exist_ok=True)`. The dir is gitignored, so the mirror leaves it out and
    // the first test recreates it; the dirty-mirror check took that for a test
    // skipping its cleanup, and schemata served nothing after the first kill
    // (flaskbb: 0 of 1796). A passing run leaves the dir too, so it's clean.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write("pytest.ini", "[pytest]\npythonpath = src\n");
    write(".gitignore", "instance/\n");
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/calc.py",
        "def double(x):\n    return x * 2\n\n\n\
         def is_big(x):\n    return x > 10\n\n\n\
         def clamp(x, lo, hi):\n    if x < lo:\n        return lo\n    if x > hi:\n        \
         return hi\n    return x\n",
    );
    write(
        "tests/conftest.py",
        "import os\n\nimport pytest\n\n\n\
         @pytest.fixture(autouse=True)\ndef app():\n    \
         os.makedirs(os.path.join(os.path.dirname(__file__), \"..\", \"instance\"), exist_ok=True)\n",
    );
    write(
        "tests/test_calc.py",
        "from pkg.calc import clamp, double, is_big\n\n\n\
         def test_double():\n    assert double(3) == 6\n\n\n\
         def test_is_big():\n    assert is_big(11)\n    assert not is_big(10)\n\n\n\
         def test_clamp():\n    assert clamp(-1, 0, 5) == 0\n    assert clamp(9, 0, 5) == 5\n    \
         assert clamp(3, 0, 5) == 3\n",
    );
    let run = |mode: &str| {
        let out = Command::cargo_bin("fermut")
            .unwrap()
            .args(["run", "--no-coverage", "--no-ty-filter", "--no-cache"])
            .args(["--no-history", "--fail-under", "0", "--jobs", "2", mode])
            .arg(proj.join("src"))
            .arg("--tests")
            .arg(proj.join("tests"))
            .env("RUST_LOG", "info")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let score = stdout.lines().find(|l| l.contains("score:")).unwrap();
        let log = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(!log.contains("didn't put them back"), "{mode}:\n{log}");
        (score.to_string(), log)
    };
    let (normal, _) = run("--no-schemata");
    let (schemata, log) = run("--schemata");
    assert_eq!(schemata, normal);
    let summary = log
        .lines()
        .find(|l| l.contains("mutants run from the schema"))
        .unwrap_or_else(|| panic!("no schemata summary in:\n{log}"));
    let served: u32 = summary
        .split("schemata: ")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap();
    assert!(served > 0, "{summary}");
}

#[test]
#[cfg(unix)]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn a_test_leaving_files_behind_under_a_mutant_doesnt_stop_schemata() {
    // agent-library trend shard 4: a mutant dropping an "output_dir must be
    // absolute" guard made a test write into cwd, and the shared mirror's
    // drift sent every later mutant in the shard down the spawn path (~1h).
    // The drift is put back once no fork is running, and serving goes on.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write("pytest.ini", "[pytest]\npythonpath = src\n");
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/calc.py",
        "def double(x):\n    return x * 2\n\n\n\
         def is_big(x):\n    return x > 10\n\n\n\
         def clamp(x, lo, hi):\n    if x < lo:\n        return lo\n    if x > hi:\n        \
         return hi\n    return x\n",
    );
    write(
        "tests/test_calc.py",
        "from pkg.calc import clamp, double, is_big\n\n\n\
         def test_double():\n    assert double(3) == 6\n\n\n\
         def test_is_big():\n    assert is_big(11)\n    if is_big(10):\n        \
         open(\"leftover.txt\", \"w\").write(\"x\")\n    assert not is_big(10)\n\n\n\
         def test_clamp():\n    assert clamp(-1, 0, 5) == 0\n    assert clamp(9, 0, 5) == 5\n    \
         assert clamp(3, 0, 5) == 3\n",
    );
    let run = |mode: &str| {
        let out = Command::cargo_bin("fermut")
            .unwrap()
            .args(["run", "--no-coverage", "--no-ty-filter", "--no-cache"])
            .args(["--no-history", "--fail-under", "0", "--jobs", "1", mode])
            .arg(proj.join("src"))
            .arg("--tests")
            .arg(proj.join("tests"))
            .env("RUST_LOG", "info")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let score = stdout.lines().find(|l| l.contains("score:")).unwrap();
        (
            score.to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };
    let (normal, _) = run("--no-schemata");
    let (schemata, log) = run("--schemata");
    assert_eq!(schemata, normal);
    assert!(log.contains("fermut put them back"), "{log}");
    assert!(
        !proj.join("leftover.txt").exists(),
        "the project stays clean"
    );
    let summary = log
        .lines()
        .find(|l| l.contains("mutants run from the schema"))
        .unwrap_or_else(|| panic!("no schemata summary in:\n{log}"));
    let served: u32 = summary
        .split("schemata: ")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap();
    assert!(served > 1, "serving went on past the first drift:\n{log}");
}

#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn pytest_ini_marks_the_project_root_under_an_outer_pyproject() {
    // #76: an app with only `pytest.ini` nested under a dir that has a
    // `pyproject.toml` mirrored the outer dir. The outer `.gitignore` drops
    // the app from that mirror (the benchmark harness's cloned repos), so
    // pytest got paths that don't exist (exit 4) and the baseline went red.
    let tmp = tempfile::tempdir().unwrap();
    let outer = tmp.path();
    let proj = outer.join("app");
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    std::fs::write(
        outer.join("pyproject.toml"),
        "[project]\nname = \"outer\"\n",
    )
    .unwrap();
    std::fs::write(outer.join(".gitignore"), "app/\n").unwrap();
    write("pytest.ini", "[pytest]\npythonpath = src\n");
    write("src/pkg/__init__.py", "");
    write("src/pkg/calc.py", "def double(x):\n    return x * 2\n");
    write(
        "tests/test_calc.py",
        "from pkg.calc import double\n\n\ndef test_double():\n    assert double(2) == 4\n",
    );
    let report = proj.join("report.json");
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(proj.join("src"))
        .arg("--tests")
        .arg(proj.join("tests"))
        .args([
            "--no-coverage",
            "--no-ty-filter",
            "--no-cache",
            "--no-history",
        ])
        .args(["--fail-under", "0", "--json"])
        .arg(&report)
        .assert()
        .success();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    let outcomes = json["outcomes"].as_array().unwrap();
    assert!(!outcomes.is_empty());
    assert!(
        outcomes.iter().any(|o| o["status"] == "killed"),
        "{outcomes:#?}"
    );
}

#[test]
#[ignore = "requires pytest on PATH; enable once env is set up"]
fn run_on_a_root_level_module_finds_the_root_tests_dir() {
    // A module beside `tests/` at the project root (no package). `run m.py`
    // looked for tests in `m.py/tests` and `run pkg` in `pkg/tests`: the
    // default tests dir was always `<target>/tests`.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write(
        "pyproject.toml",
        "[project]\nname = \"m\"\nversion = \"0\"\n",
    );
    write("m.py", "def add(a, b):\n    return a + b\n");
    write("pkg/__init__.py", "def sub(a, b):\n    return a - b\n");
    write(
        "tests/test_m.py",
        "from m import add\nfrom pkg import sub\n\n\ndef test_add():\n    assert add(1, 2) == 3\n\n\ndef test_sub():\n    assert sub(3, 1) == 2\n",
    );
    for target in ["m.py", "pkg"] {
        let report = proj.join("report.json");
        Command::cargo_bin("fermut")
            .unwrap()
            .current_dir(proj)
            .args(["run", target])
            .args([
                "--no-coverage",
                "--no-ty-filter",
                "--no-cache",
                "--no-history",
            ])
            .args(["--fail-under", "0", "--json"])
            .arg(&report)
            .assert()
            .success();
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        let outcomes = json["outcomes"].as_array().unwrap();
        assert!(
            outcomes.iter().any(|o| o["status"] == "killed"),
            "{target}: {outcomes:#?}"
        );
    }
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn a_plugin_importing_the_broken_package_is_a_kill() {
    // #59: a `-p` plugin that imports the package under test (trio's
    // `-p trio._tests.pytest_plugin`). A mutant breaking that import makes
    // pytest 9.2 exit 3 ("Error while loading plugin"), which scored `error`;
    // pytest 9.1 crashed with exit 1. Either way it must be a kill.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write(
        "pyproject.toml",
        "[tool.fermut]\nsource_root = \"src\"\ntests = \"tests\"\n\n\
         [tool.pytest.ini_options]\npythonpath = [\"src\", \".\"]\n",
    );
    write(
        "src/pkg/__init__.py",
        "from pkg.m import LIMIT  # noqa: F401\n",
    );
    write(
        "src/pkg/m.py",
        "LIMIT = int(\"3\")\n\n\ndef double(x):\n    return x * 2\n",
    );
    write("plug.py", "import pkg  # noqa: F401\n");
    write(
        "tests/test_m.py",
        "from pkg.m import double\n\n\ndef test_double():\n    assert double(2) == 4\n",
    );
    let report = proj.join("report.json");
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(proj.join("src"))
        .arg("--tests")
        .arg(proj.join("tests"))
        .args([
            "--no-coverage",
            "--no-ty-filter",
            "--no-cache",
            "--no-history",
        ])
        .args([
            "--pytest-arg=-p",
            "--pytest-arg=plug",
            "--fail-under",
            "0",
            "--json",
        ])
        .arg(&report)
        .assert()
        .success();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    let line1: Vec<&serde_json::Value> = json["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["mutant"]["line"] == 1 && o["status"] != "skipped")
        .collect();
    let breaks_import = line1
        .iter()
        .find(|o| o["mutant"]["replacement"] == "\"\"")
        .expect("int(\"3\") → int(\"\") mutant");
    assert_eq!(breaks_import["status"], "killed", "{breaks_import:#?}");
    assert!(
        line1.iter().all(|o| o["status"] != "error"),
        "no exit-3 errors: {line1:#?}"
    );
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn tests_writing_under_home_neither_race_nor_touch_the_real_home() {
    // #57: tests that create and remove a fixed dir under `~` (typer's
    // `get_app_dir`) failed each other across parallel workers, each failure
    // a false kill, and wrote into the user's home. They never check `f`, so
    // every mutant must survive, and the "real" HOME given to fermut must
    // stay empty.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    let real_home = tmp.path().join("real-home");
    std::fs::create_dir_all(&real_home).unwrap();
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
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/m.py",
        "def f(x):\n    y = x + 1\n    z = y * 2\n    if z > 3:\n        return z - 1\n    return z\n",
    );
    let race = "import pathlib, time\nfrom pkg.m import f\n\n\n\
                def test_app_dir():\n    try:\n        f(3)\n    except Exception:\n        pass\n    d = pathlib.Path.home() / \".fermut-e2e-appdir\"\n    \
                assert not d.exists()\n    d.mkdir()\n    time.sleep(0.3)\n    d.rmdir()\n";
    for i in 0..4 {
        write(&format!("tests/test_race_{i}.py"), race);
    }
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(&proj)
        .env("HOME", &real_home)
        .assert()
        .success();
    let report = proj.join("report.json");
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("run")
        .arg(proj.join("src"))
        .arg("--tests")
        .arg(proj.join("tests"))
        .arg("--coverage")
        .arg(proj.join(".coverage"))
        .args([
            "--no-ty-filter",
            "--no-cache",
            "--no-history",
            "--jobs",
            "4",
        ])
        .args(["--fail-under", "0", "--json"])
        .arg(&report)
        .env("HOME", &real_home)
        .assert()
        .success();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    let ran: Vec<&serde_json::Value> = json["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["status"] != "skipped")
        .collect();
    assert!(ran.len() >= 4, "{ran:#?}");
    assert!(
        ran.iter().all(|o| o["status"] == "survived"),
        "no test checks f, so a kill here is the race: {ran:#?}"
    );
    // `fermut coverage` uses rstest when it is installed, and rstest keeps its
    // own cache there. `remove_dir` leaves a `.cache` that holds anything else.
    let _ = std::fs::remove_dir_all(real_home.join(".cache/rstest"));
    let _ = std::fs::remove_dir(real_home.join(".cache"));
    let left: Vec<_> = std::fs::read_dir(&real_home).unwrap().collect();
    assert!(left.is_empty(), "wrote into the real home: {left:?}");
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn deselected_tests_skip_their_mutants_as_selection() {
    // #47: a mutant only a deselected test covers used to run with every one
    // of its tests deselected, so pytest exited 5 and it scored `error`. The
    // baseline reports what pytest deselected and those mutants skip as
    // `selection`, whether deselected from the pytest args or `addopts`.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    let pyproject = |addopts: &str| {
        format!(
            "[tool.fermut]\nsource_root = \"src\"\ntests = \"tests\"\n\n\
             [tool.pytest.ini_options]\npythonpath = [\"src\"]\naddopts = \"{addopts}\"\n"
        )
    };
    write("pyproject.toml", &pyproject(""));
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/m.py",
        "def fa(x):\n    return x + 1\n\n\ndef fb(x):\n    return x * 3\n",
    );
    write(
        "tests/test_a.py",
        "from pkg.m import fa\n\n\ndef test_fa():\n    assert fa(1) == 2\n",
    );
    write(
        "tests/test_b.py",
        "from pkg.m import fb\n\n\ndef test_fb():\n    assert fb(2) == 6\n",
    );
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(proj)
        .assert()
        .success();

    let check = |outcomes: Vec<serde_json::Value>| {
        let at_line = |line: u32| -> Vec<&serde_json::Value> {
            outcomes
                .iter()
                .filter(|o| o["mutant"]["line"] == line)
                .collect()
        };
        assert!(
            outcomes.iter().all(|o| o["status"] != "error"),
            "no mutant may error: {outcomes:#?}"
        );
        let fa = at_line(2);
        assert!(
            !fa.is_empty() && fa.iter().all(|o| o["status"] == "killed"),
            "{fa:#?}"
        );
        let fb = at_line(6);
        assert!(
            !fb.is_empty()
                && fb
                    .iter()
                    .all(|o| o["status"] == "skipped" && o["filter"] == "selection"),
            "fb is covered only by deselected test_b: {fb:#?}"
        );
    };
    check(run_outcomes(
        proj,
        &["--pytest-arg=-k", "--pytest-arg=not test_fb"],
    ));
    write("pyproject.toml", &pyproject("--deselect tests/test_b.py"));
    check(run_outcomes(proj, &[]));
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn conftest_import_break_is_killed_and_plugin_matches_fallback() {
    // A conftest that imports the mutated module fails before pytest starts a
    // session (exit 4, no node-id error). That must be a kill, both through
    // the reporter plugin (`conftest_error` event) and through the
    // `--no-pytest-plugin` fallback (the `--collect-only` probe). The two
    // paths must agree on every verdict and both name the killing test.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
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
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/registry.py",
        "def check(name):\n    if not name:\n        raise ValueError(\"empty name\")\n    \
         return name\n\n\ndef double(x):\n    return x * 2\n\n\nDEFAULT = check(\"default\")\n",
    );
    write("tests/conftest.py", "import pkg.registry  # noqa: F401\n");
    // Two tests cover `double`, so the killer can't be read off a sole id.
    write(
        "tests/test_registry.py",
        "from pkg.registry import check, double\n\n\ndef test_check():\n    \
         assert check(\"a\") == \"a\"\n\n\ndef test_double():\n    assert double(3) == 6\n\n\n\
         def test_double_again():\n    assert double(1) + double(2) == 6\n",
    );
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(proj)
        .assert()
        .success();

    let verdicts = |outcomes: &[serde_json::Value]| -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = outcomes
            .iter()
            .map(|o| (o["mutant"]["id"].to_string(), o["status"].to_string()))
            .collect();
        v.sort();
        v
    };
    let with_plugin = run_outcomes(proj, &[]);
    let fallback = run_outcomes(proj, &["--no-pytest-plugin"]);

    for (label, outcomes) in [("plugin", &with_plugin), ("fallback", &fallback)] {
        let errored: Vec<_> = outcomes.iter().filter(|o| o["status"] == "error").collect();
        assert!(
            errored.is_empty(),
            "{label}: conftest import breaks must not be errors: {errored:#?}"
        );
        let guard_killed = outcomes
            .iter()
            .any(|o| o["status"] == "killed" && o["mutant"]["line"] == 2);
        assert!(
            guard_killed,
            "{label}: guard mutant on line 2 must be killed"
        );
        let double_killer = outcomes.iter().find_map(|o| {
            (o["status"] == "killed" && o["mutant"]["line"] == 8)
                .then(|| o["killer"].as_str().map(str::to_string))
                .flatten()
        });
        assert!(
            double_killer.is_some_and(|k| k.starts_with("tests/test_registry.py::test_double")),
            "{label}: a killed `double` mutant names its killing test"
        );
    }
    assert_eq!(
        verdicts(&with_plugin),
        verdicts(&fallback),
        "the reporter plugin must not change any verdict"
    );
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn warning_filter_import_break_is_killed_with_and_without_plugin() {
    // A `filterwarnings` entry naming a warning class in the mutated module
    // imports it while pytest configures (exit 4, no session). pytest < 9.2
    // reports it through the reporter's `config_error` event; 9.2 applies the
    // filters before loading `-p` plugins, so there only the `--collect-only`
    // probe sees it. Either way it is a kill, and both paths agree.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    let write = |rel: &str, body: &str| {
        let p = proj.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write(
        "pyproject.toml",
        "[tool.fermut]\nsource_root = \"src\"\ntests = \"tests\"\n\n\
         [tool.pytest.ini_options]\npythonpath = [\"src\"]\n\
         filterwarnings = [\"ignore::pkg.warn.W\"]\n",
    );
    write("src/pkg/__init__.py", "");
    write(
        "src/pkg/warn.py",
        "def check(name):\n    if not name:\n        raise ValueError(\"empty name\")\n    \
         return name\n\n\nclass W(Warning):\n    pass\n\n\nDEFAULT = check(\"default\")\n",
    );
    write(
        "tests/test_warn.py",
        "from pkg.warn import check\n\n\ndef test_check():\n    assert check(\"a\") == \"a\"\n",
    );
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("coverage")
        .arg(proj)
        .assert()
        .success();

    let verdicts = |outcomes: &[serde_json::Value]| -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = outcomes
            .iter()
            .map(|o| (o["mutant"]["id"].to_string(), o["status"].to_string()))
            .collect();
        v.sort();
        v
    };
    let with_plugin = run_outcomes(proj, &[]);
    let fallback = run_outcomes(proj, &["--no-pytest-plugin"]);
    for (label, outcomes) in [("plugin", &with_plugin), ("fallback", &fallback)] {
        let errored: Vec<_> = outcomes.iter().filter(|o| o["status"] == "error").collect();
        assert!(
            errored.is_empty(),
            "{label}: warning-filter import breaks must not be errors: {errored:#?}"
        );
        assert!(
            outcomes
                .iter()
                .any(|o| o["status"] == "killed" && o["mutant"]["line"] == 2),
            "{label}: guard mutant on line 2 must be killed"
        );
    }
    assert_eq!(
        verdicts(&with_plugin),
        verdicts(&fallback),
        "the reporter plugin must not change any verdict"
    );
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn pytest_fermut_front_end_runs_and_gates() {
    // `pytest --fermut` (python/pytest_fermut/plugin.py) against the real
    // binary: green suite → `fermut coverage` + `fermut run` → survivors in the
    // terminal summary and a failed session; a met `--fermut-min-score` passes.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let plugin_src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python");
    let fermut = assert_cmd::cargo::cargo_bin("fermut");
    let pytest = |extra: &[&str]| {
        let mut cmd = std::process::Command::new("python");
        cmd.args([
            "-m",
            "pytest",
            "-p",
            "pytest_fermut.plugin",
            "-p",
            "no:cacheprovider",
        ])
        .args([
            "--fermut",
            "--fermut-arg=--no-cache",
            "--fermut-arg=--no-history",
        ])
        .args(extra)
        .current_dir(&sample)
        .env("PYTHONPATH", &plugin_src)
        .env("FERMUT_BIN", &fermut)
        .env_remove("FERMUT_CHILD");
        cmd.output().expect("spawn python -m pytest")
    };

    let gated = pytest(&[]);
    let out = String::from_utf8_lossy(&gated.stdout);
    assert_eq!(
        gated.status.code(),
        Some(1),
        "survivors fail the session:\n{out}"
    );
    assert!(out.contains("= fermut ="), "{out}");
    assert!(out.contains("surviving mutants"), "{out}");
    assert!(out.contains("mutation gate failed"), "{out}");
    assert!(
        sample.join(".coverage").is_file(),
        "`fermut coverage` built the per-test coverage DB first"
    );

    let passed = pytest(&["--fermut-min-score=50"]);
    let out = String::from_utf8_lossy(&passed.stdout);
    assert_eq!(
        passed.status.code(),
        Some(0),
        "a met min score passes:\n{out}"
    );
    assert!(out.contains("mutation score"), "{out}");
    assert!(!out.contains("mutation gate failed"), "{out}");
}

#[test]
#[ignore = "requires pytest + coverage on PATH; enable once env is set up"]
fn baseline_reports_grade_and_anchors_trend() {
    // `baseline` writes `.coverage`, its fingerprint sidecar, and `.fermut/`
    // (history) into the project it runs against. Point it at a throwaway copy,
    // not the checked-in sample: writing into the shared tree pollutes a dev's
    // working dir and — under `cargo test`'s parallelism — races a sibling test
    // that copies the same sample, leaking a stale `.coverage` into that copy.
    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);

    // `baseline` builds coverage, runs a sampled mutation pass over covered
    // code, and emits the graded verdict. `--full` for determinism (no
    // sampling), JSON so we can assert on field names. The sample's weak
    // `in_range` boundary test guarantees survivors, so the score is well
    // under 100% — enough to exercise the gap + grade path.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("baseline")
        .arg(&sample)
        .arg("--full")
        .arg("--format")
        .arg("json")
        .assert()
        .success() // baseline reports; it does not gate, so exit 0
        .stdout(contains("\"mutation_score\""))
        .stdout(contains("\"grade\""))
        .stdout(contains("\"worst_files\""));
    // stdout is the JSON document and nothing else: the coverage build it runs
    // first must keep its progress (and pytest's session) off stdout, or
    // `fermut baseline --format json > baseline.json` writes an unparsable file.
    let out = Command::cargo_bin("fermut")
        .unwrap()
        .arg("baseline")
        .arg(&sample)
        .arg("--format")
        .arg("json")
        .output()
        .unwrap();
    serde_json::from_slice::<serde_json::Value>(&out.stdout)
        .expect("baseline --format json stdout is a single JSON document");

    // The run wrote a history entry flagged `baseline: true`; `trend` marks
    // it as the anchor in its table.
    Command::cargo_bin("fermut")
        .unwrap()
        .arg("trend")
        .arg(&sample)
        .assert()
        .success()
        .stdout(contains("[baseline]"));
}

#[test]
#[ignore = "requires pytest + coverage on PATH; enable once env is set up"]
fn baseline_tests_every_mutant_when_the_default_sample_scores_none() {
    // One covered mutant. An explicit `--sample` that scores nothing keeps the
    // user's choice, while a scoreless default sample falls back to testing
    // every mutant rather than reporting N/A. The explicit case uses 0, not
    // 0.1: mutant ids carry the tempdir path, so whether a 10% sample admits
    // the lone mutant changes from run to run.
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::create_dir_all(proj.join("tests")).unwrap();
    std::fs::write(
        proj.join("pyproject.toml"),
        "[project]\nname = \"tiny\"\nversion = \"0\"\n\
         [tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("fermut.toml"),
        "source_root = \"src\"\ntests = \"tests\"\nty_filter = false\n\
         ops = [\"arith-op-swap\"]\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("src/tiny.py"),
        "def add(a, b):\n    return a + b\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("tests/test_tiny.py"),
        "from tiny import add\n\n\ndef test_add():\n    assert add(2, 3) == 5\n",
    )
    .unwrap();

    let scored = |extra: &[&str]| -> u64 {
        let out = Command::cargo_bin("fermut")
            .unwrap()
            .arg("baseline")
            .arg(proj)
            .args(["--format", "json"])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["scored"].as_u64().unwrap()
    };
    assert_eq!(scored(&["--sample", "0"]), 0, "explicit sample is kept");
    assert_eq!(scored(&[]), 1, "default sample falls back to every mutant");
}

#[test]
#[ignore = "requires pytest + coverage on PATH; enable once env is set up"]
fn mcp_stdout_stays_json_rpc_while_a_tool_runs_pytest() {
    // `fermut_baseline` builds coverage, which runs pytest. Every line the
    // server writes to stdout must still be a JSON-RPC message: one stray
    // line and an MCP client drops the connection.
    use std::io::Write;
    use std::process::Stdio;

    let tmp = tempfile::tempdir().unwrap();
    let sample = tmp.path().join("sample");
    copy_dir(&sample_path(), &sample);
    let call = serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "fermut_baseline", "arguments": {"path": sample}},
    });
    let requests = format!(
        "{}\n{call}\n",
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"0"}}}"#
    );

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("fermut"))
        .arg("mcp")
        .current_dir(&sample)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Closing stdin after the requests ends the server once it has answered.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(requests.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8(out.stdout).unwrap();
    let messages: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("non-JSON-RPC line {l:?}: {e}")))
        .collect();
    assert_eq!(messages.len(), 2, "one response per request:\n{stdout}");
    let result = &messages[1]["result"];
    assert!(!result.is_null(), "baseline call failed: {}", messages[1]);
}
