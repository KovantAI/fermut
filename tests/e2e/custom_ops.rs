//! `custom_ops`: a project's own operators, from the config line to a verdict.

use std::collections::BTreeMap;
use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;

const OPS: &str = r#"
import ast


def drop_timeout(node):
    if isinstance(node, ast.Call):
        for kw in node.keywords:
            if kw.arg == "timeout":
                yield kw.value, "None"


def skip_body(node):
    if isinstance(node, ast.If):
        yield node.test, "False"


def broken(node):
    yield node.nope
"#;

/// A project with `acme_ops.py` beside `src/`; `ops` fills `custom_ops`.
fn project(ops: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let write = |rel: &str, body: &str| {
        let p = tmp.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    write(
        "pyproject.toml",
        &format!(
            "[tool.fermut]\nsource_root = \"src\"\ntests = \"tests\"\n\
             [tool.fermut.custom_ops]\n{ops}\n\
             [tool.pytest.ini_options]\npythonpath = [\"src\"]\n"
        ),
    );
    write("acme_ops.py", OPS);
    write(
        "src/net.py",
        "def send(url, timeout):\n    return (url, timeout)\n\n\n\
         def fetch(url):\n    if not url:\n        raise ValueError(\"é\")\n    \
         return send(\n        url,\n        timeout=5,\n    )\n\n\n\
         def ping(url):\n    return send(url, timeout=1)[0]\n",
    );
    write(
        "tests/test_net.py",
        "import pytest\nfrom net import fetch, ping\n\n\n\
         def test_fetch():\n    assert fetch(\"u\") == (\"u\", 5)\n\n\n\
         def test_empty():\n    with pytest.raises(ValueError):\n        fetch(\"\")\n\n\n\
         def test_ping():\n    assert ping(\"u\") == \"u\"\n",
    );
    tmp
}

fn fermut(proj: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("fermut")
        .unwrap()
        .args(args)
        .current_dir(proj)
        .assert()
}

const BOTH: &str = "drop-timeout = \"acme_ops:drop_timeout\"\nskip-body = \"acme_ops:skip_body\"";

#[test]
fn list_shows_custom_mutants_beside_the_built_in_ones() {
    let tmp = project(BOTH);
    fermut(tmp.path(), &["list", "--no-ty-filter"])
        .success()
        .stdout(
            contains("[custom:drop-timeout] `5` → `None`")
                .and(contains("[custom:drop-timeout] `1` → `None`"))
                .and(contains("[custom:skip-body] `not url` → `False`"))
                .and(contains("[return-value-to-none]")),
        );
    fermut(
        tmp.path(),
        &["list", "--no-ty-filter", "--ops", "custom:skip-body"],
    )
    .success()
    .stdout(contains("1 mutant(s) total"));
    assert!(!tmp.path().join("__pycache__").exists());
}

#[test]
fn a_broken_operator_stops_the_run() {
    let tmp = project("broken = \"acme_ops:broken\"");
    fermut(tmp.path(), &["list"])
        .code(3)
        .stderr(contains("custom operator `broken`").and(contains("AttributeError")));
    let tmp = project("gone = \"acme_ops:gone\"");
    fermut(tmp.path(), &["list"])
        .code(3)
        .stderr(contains("can't load `acme_ops:gone`"));
}

#[test]
#[ignore = "requires pytest + pytest-cov + coverage on PATH; enable once env is set up"]
fn custom_mutants_get_verdicts_and_are_cached() {
    let tmp = project(BOTH);
    let proj = tmp.path();
    fermut(proj, &["coverage"]).success();
    // `line operator replacement` → status.
    let run = |extra: &[&str]| -> BTreeMap<String, String> {
        let args = ["run", "--no-ty-filter", "--no-fail", "--json", "r.json"];
        fermut(proj, &[&args, extra].concat()).success();
        let raw = std::fs::read_to_string(proj.join("r.json")).unwrap();
        let report: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let outcomes = report["outcomes"].as_array().unwrap().iter();
        outcomes
            .map(|o| {
                let m = &o["mutant"];
                let key = format!("{} {} {}", m["line"], m["operator"], m["replacement"]);
                (key, o["status"].as_str().unwrap().to_string())
            })
            .collect()
    };
    let spawned = run(&["--no-schemata", "--no-cache"]);
    let status = |line: u32, op: &str, repl: &str| {
        let key = format!("{line} \"custom:{op}\" \"{repl}\"");
        spawned.get(&key).map(String::as_str)
    };
    // A continuation line, whose tests come from its statement's.
    assert_eq!(
        status(10, "drop-timeout", "None"),
        Some("killed"),
        "{spawned:?}"
    );
    assert_eq!(status(6, "skip-body", "False"), Some("killed"));
    assert_eq!(status(15, "drop-timeout", "None"), Some("survived"));

    if cfg!(unix) {
        assert_eq!(spawned, run(&["--schemata", "--jobs", "1", "--no-cache"]));
    }
    assert_eq!(spawned, run(&["--cache-audit-rate", "0"]));
    // Again: every verdict comes from the cache, so no test runs.
    let cached = [
        "run",
        "--no-ty-filter",
        "--no-fail",
        "--cache-audit-rate",
        "0",
    ];
    fermut(proj, &cached)
        .success()
        .stderr(contains("every mutant is cached or filtered"));

    // A report opens without the operator's code or config line.
    std::fs::write(proj.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
    std::fs::remove_file(proj.join("acme_ops.py")).unwrap();
    fermut(proj, &["show", "r.json"]).stdout(contains("custom:drop-timeout"));
}
