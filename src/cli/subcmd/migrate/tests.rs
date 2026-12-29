use super::cosmic_ray::translate_cosmic_ray_key;
use super::mutmut::{find_mutmut_table, load_table_at, scan_mutmut_ci, translate_mutmut_key};
use super::*;
use tempfile::tempdir;

#[test]
fn load_table_at_does_not_treat_tool_fermut_as_mutmut() {
    // Regression: load_table_at used to fall back to [tool.fermut] when
    // [tool.mutmut] was absent. A user passing `--config pyproject.toml`
    // with only fermut config would have valid fermut keys (source_root,
    // runner, ...) routed through translate_mutmut_key and reported as
    // "unknown mutmut key".
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("pyproject.toml");
    fs::write(
        &p,
        "[tool.fermut]\nsource_root = \"src/\"\nrunner = \"pytest\"\n",
    )
    .unwrap();
    let (_, tbl) = load_table_at(&p).unwrap();
    assert!(!tbl.contains_key("source_root"));
    assert!(!tbl.contains_key("runner"));
}

#[test]
fn ini_parser_extracts_section() {
    let text = "\
[other]
x = 1

[mutmut]
paths_to_mutate = src/
tests_dir = tests
runner = python -m pytest -x -q
use_coverage = True

[third]
y = 2
";
    let tbl = parse_ini_section(text, "mutmut").unwrap();
    assert_eq!(tbl.get("paths_to_mutate").map(String::as_str), Some("src/"));
    assert_eq!(tbl.get("tests_dir").map(String::as_str), Some("tests"));
    assert_eq!(
        tbl.get("runner").map(String::as_str),
        Some("python -m pytest -x -q")
    );
    assert_eq!(tbl.get("use_coverage").map(String::as_str), Some("True"));
}

#[test]
fn ini_parser_skips_when_section_absent() {
    let text = "[other]\nx = 1\n";
    assert!(parse_ini_section(text, "mutmut").is_none());
}

#[test]
fn runner_command_picks_pytest_and_keeps_args() {
    let mut tx = Translation::default();
    apply_runner_command("python -m pytest -x -q", "runner", &mut tx);
    assert_eq!(tx.config.runner, Some("pytest"));
    assert_eq!(tx.config.pytest_args, vec!["-x", "-q"]);
    assert!(tx.unmapped.is_empty());
}

#[test]
fn runner_command_picks_unittest() {
    let mut tx = Translation::default();
    apply_runner_command("python -m unittest discover", "runner", &mut tx);
    assert_eq!(tx.config.runner, Some("unittest"));
    assert_eq!(tx.config.pytest_args, vec!["discover"]);
    assert!(tx.unmapped.is_empty());
}

#[test]
fn unrecognized_runner_surfaces_under_manual_review() {
    // tox / nose2 / cargo test etc. used to vanish silently. They must
    // land in `unmapped` with the original key so the CLI prints them.
    for cmd in ["tox -e py311", "nose2", "cargo test"] {
        let mut tx = Translation::default();
        apply_runner_command(cmd, "runner", &mut tx);
        assert!(tx.config.runner.is_none(), "{cmd} should not set runner");
        assert!(tx.config.pytest_args.is_empty());
        assert_eq!(tx.unmapped.len(), 1, "{cmd} should be unmapped");
        let (k, why) = &tx.unmapped[0];
        assert_eq!(k, "runner");
        assert!(why.contains(cmd), "reason should quote the command: {why}");
    }
}

#[test]
fn cosmic_ray_unrecognized_test_command_surfaces() {
    let mut tx = Translation::default();
    let v = toml::Value::String("tox -e mutate".into());
    translate_cosmic_ray_key("test-command", &v, &mut tx);
    assert!(tx.config.runner.is_none());
    assert_eq!(tx.unmapped.len(), 1);
    assert_eq!(tx.unmapped[0].0, "test-command");
}

#[test]
fn mutmut_keys_translate_to_fermut_config() {
    let mut tx = Translation::default();
    translate_mutmut_key("paths_to_mutate", "\"src/\"", &mut tx);
    translate_mutmut_key("tests_dir", "\"tests\"", &mut tx);
    translate_mutmut_key("runner", "\"python -m pytest -x -q\"", &mut tx);
    translate_mutmut_key("use_coverage", "true", &mut tx);
    assert_eq!(tx.config.source_root, vec![PathBuf::from("src/")]);
    assert_eq!(tx.config.tests, [PathBuf::from("tests")]);
    assert_eq!(tx.config.runner, Some("pytest"));
    assert_eq!(tx.config.pytest_args, vec!["-x", "-q"]);
    assert_eq!(tx.config.coverage, Some(PathBuf::from(".coverage")));
    assert!(tx.unmapped.is_empty());
}

#[test]
fn mutmut_3_keys_translate_to_fermut_config() {
    let mut tx = Translation::default();
    translate_mutmut_key("source_paths", "[\"src/\"]", &mut tx);
    translate_mutmut_key(
        "pytest_add_cli_args_test_selection",
        "[\"tests/\"]",
        &mut tx,
    );
    translate_mutmut_key(
        "pytest_add_cli_args",
        "[\"-x\", \"-q\", \"-m\", \"not slow\"]",
        &mut tx,
    );
    translate_mutmut_key("mutate_only_covered_lines", "true", &mut tx);
    assert_eq!(tx.config.source_root, vec![PathBuf::from("src/")]);
    assert_eq!(tx.config.tests, [PathBuf::from("tests/")]);
    assert_eq!(tx.config.pytest_args, vec!["-x", "-q", "-m", "not slow"]);
    assert_eq!(tx.config.coverage, Some(PathBuf::from(".coverage")));
    assert!(tx.unmapped.is_empty(), "unmapped: {:?}", tx.unmapped);
}

#[test]
fn mutmut_3_skip_lists_translate_to_exclude_and_ignore_patterns() {
    let mut tx = Translation::default();
    translate_mutmut_key("source_paths", "[\"src/\"]", &mut tx);
    translate_mutmut_key(
        "do_not_mutate",
        "[\"src/legacy/*\", \"src/gen.py\"]",
        &mut tx,
    );
    // As `toml_table_to_strings` renders it: backslashes escaped.
    translate_mutmut_key(
        "do_not_mutate_patterns",
        r#"["log\\.debug\\(", "^\\s*assert "]"#,
        &mut tx,
    );
    translate_mutmut_key("only_mutate", "[\"src/core/*\"]", &mut tx);
    normalize_excludes_against_source_root(&mut tx);
    assert_eq!(tx.config.exclude, vec!["legacy/*", "gen.py"]);
    assert_eq!(
        tx.config.ignore_patterns,
        vec![r"log\.debug\(", r"^\s*assert "]
    );
    // Kept project-relative: `include` takes that form.
    assert_eq!(tx.config.include, ["src/core/*"]);
    assert!(tx.unmapped.is_empty(), "{:?}", tx.unmapped);

    // The rendered body must parse back to the same regexes.
    let body = render_fermut_body(&tx.config);
    let parsed: toml::Value = toml::from_str(&body).unwrap();
    assert_eq!(parsed["include"][0].as_str(), Some("src/core/*"));
    let pats: Vec<&str> = parsed["ignore_patterns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(pats, vec![r"log\.debug\(", r"^\s*assert "]);
}

#[test]
fn pragma_rewrite_maps_region_forms() {
    let tmp = tempdir().unwrap();
    let a = tmp.path().join("a.py");
    fs::write(
        &a,
        "# pragma: no mutate start\nx = 1\n# pragma: no mutate: end\n\
             if x:  # pragma: no mutate block\n    y = 2  # pragma: no mutate\n\
             z = 3  # pragma: no mutate blocked\n",
    )
    .unwrap();
    let touched = rewrite_pragmas(tmp.path(), false).unwrap();
    assert_eq!(touched[0].1, 5);
    assert_eq!(
        fs::read_to_string(&a).unwrap(),
        "# fermut: ignore-start\nx = 1\n# fermut: ignore-end\n\
             if x:  # fermut: ignore-block\n    y = 2  # fermut: ignore\n\
             z = 3  # fermut: ignore blocked\n"
    );
}

#[test]
fn pragma_rewrite_keeps_other_items_of_a_combined_pragma() {
    let tmp = tempdir().unwrap();
    let a = tmp.path().join("a.py");
    fs::write(
        &a,
        "x = 1  # pragma: no cover, no mutate\n\
             y = 2  # pragma: no mutate, no cover\n\
             # pragma: no branch, no mutate start\n\
             z = 3  # pragma: no cover\n",
    )
    .unwrap();
    // "no mutate" outside a pragma comment: not a marker, file untouched.
    let prose = tmp.path().join("b.py");
    fs::write(&prose, "# these lines have no mutate pragma\n").unwrap();
    let touched = rewrite_pragmas(tmp.path(), false).unwrap();
    assert_eq!(touched.len(), 1, "{touched:?}");
    assert_eq!(touched[0].1, 3);
    assert_eq!(
        fs::read_to_string(&a).unwrap(),
        "x = 1  # fermut: ignore  # pragma: no cover\n\
             y = 2  # fermut: ignore  # pragma: no cover\n\
             # fermut: ignore-start  # pragma: no branch\n\
             z = 3  # pragma: no cover\n"
    );
}

#[test]
fn mutmut_3_type_check_command_surfaces_as_replaced_by_ty() {
    let mut tx = Translation::default();
    translate_mutmut_key(
        "type_check_command",
        "[\"mypy\", \"--strict\", \"src\"]",
        &mut tx,
    );
    let (k, why) = tx.unmapped.first().expect("should be unmapped");
    assert_eq!(k, "type_check_command");
    assert!(why.contains("ty"), "reason should mention ty: {why}");
}

#[test]
fn mutmut_3_test_selection_list_becomes_a_tests_list() {
    let mut tx = Translation::default();
    translate_mutmut_key(
        "pytest_add_cli_args_test_selection",
        "[\"tests/\", \"integration/\"]",
        &mut tx,
    );
    assert!(tx.unmapped.is_empty(), "{:?}", tx.unmapped);
    let body = render_fermut_body(&tx.config);
    assert_eq!(body, "tests = [\"tests/\", \"integration/\"]\n");
    let parsed: crate::config::file::FileConfig = toml::from_str(&body).unwrap();
    assert_eq!(parsed.tests, tx.config.tests);
}

#[test]
fn mutmut_mixed_1x_and_3x_block_merges_additively() {
    // Some projects partially port keys to 3.x while still carrying
    // 1.x ones. Both spellings of the same knob should land in the
    // same fermut output, and `runner` + `pytest_add_cli_args` must
    // compose into a single `pytest_args` list rather than clobber.
    let mut tx = Translation::default();
    // Sorted iteration order matches what mutmut.rs feeds in via
    // BTreeMap. `pytest_add_cli_args` < `runner` alphabetically.
    translate_mutmut_key("paths_to_mutate", "\"src/\"", &mut tx);
    translate_mutmut_key("pytest_add_cli_args", "[\"-q\"]", &mut tx);
    translate_mutmut_key("runner", "\"python -m pytest -x\"", &mut tx);
    translate_mutmut_key("source_paths", "[\"lib/\"]", &mut tx);
    // 3.x source_paths wins (later in sort order).
    assert_eq!(tx.config.source_root, vec![PathBuf::from("lib/")]);
    // Runner picked, and both arg sources contributed.
    assert_eq!(tx.config.runner, Some("pytest"));
    assert_eq!(tx.config.pytest_args, vec!["-q", "-x"]);
    assert!(tx.unmapped.is_empty(), "unmapped: {:?}", tx.unmapped);
}

/// Translate a whole `[tool.mutmut]` table, conflicts included.
fn translate_table(body: &str) -> Translation {
    let tmp = tempdir().unwrap();
    let text = format!("[tool.mutmut]\n{body}");
    fs::write(tmp.path().join("pyproject.toml"), text).unwrap();
    super::mutmut::translate_mutmut(tmp.path(), None).unwrap()
}

#[test]
fn mutmut_conflicting_old_and_new_keys_prefer_current_and_warn() {
    let tx = translate_table(
        "paths_to_mutate = \"old/\"\nsource_paths = [\"src/\"]\n\
         tests-dir = \"tests_old/\"\npytest_add_cli_args_test_selection = [\"tests/\"]\n",
    );
    assert_eq!(tx.config.source_root, [PathBuf::from("src/")]);
    // mutmut 3 runs both.
    assert_eq!(
        tx.config.tests,
        [PathBuf::from("tests/"), PathBuf::from("tests_old/")]
    );
    let keys: Vec<_> = tx.unmapped.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["paths_to_mutate"]);
    assert!(tx.unmapped[0].1.contains("old/"), "{:?}", tx.unmapped);
}

#[test]
fn mutmut_old_and_new_keys_that_agree_do_not_warn() {
    let tx = translate_table(
        "tests_dir = [\"tests\"]\npytest_add_cli_args_test_selection = [\"tests/\"]\n",
    );
    assert_eq!(tx.config.tests, [PathBuf::from("tests")]);
    assert!(tx.unmapped.is_empty(), "{:?}", tx.unmapped);
}

#[test]
fn mutmut_old_key_wins_when_current_one_has_no_path() {
    let tx = translate_table("tests_dir = \"t\"\npytest_add_cli_args_test_selection = []\n");
    assert_eq!(tx.config.tests, [PathBuf::from("t")]);
    assert!(tx.unmapped.is_empty(), "{:?}", tx.unmapped);

    let tx = translate_table(
        "tests_dir = \"t\"\npytest_add_cli_args_test_selection = [\"-m\", \"unit\"]\n",
    );
    assert_eq!(tx.config.tests, [PathBuf::from("t")]);
    assert_eq!(tx.unmapped[0].0, "pytest_add_cli_args_test_selection");
    assert!(tx.unmapped[0].1.contains("`-m unit`"), "{:?}", tx.unmapped);

    let tx = translate_table(
        "pytest_add_cli_args_test_selection = [\"a\", \"b/test_x.py::test_y\", \"-k\", \"z\"]\n",
    );
    assert_eq!(tx.config.tests, [PathBuf::from("a")]);
    assert!(
        tx.unmapped[0].1.contains("`b/test_x.py::test_y -k z`"),
        "{:?}",
        tx.unmapped
    );
}

#[test]
fn mutmut_3_test_selection_options_with_a_value_become_pytest_args() {
    // An entry after one is still a path.
    let tx = translate_table(
        "pytest_add_cli_args = [\"-q\"]\n\
         pytest_add_cli_args_test_selection = [\"tests/\", \"--ignore=tests/slow\", \"more/\"]\n",
    );
    assert_eq!(
        tx.config.tests,
        [PathBuf::from("tests/"), PathBuf::from("more/")]
    );
    assert_eq!(tx.config.pytest_args, ["-q", "--ignore=tests/slow"]);
    assert!(tx.unmapped.is_empty(), "{:?}", tx.unmapped);

    // Only what can't be told apart stays for the user.
    let tx = translate_table(
        "pytest_add_cli_args_test_selection = [\"t\", \"-m\", \"unit\", \"--ignore=t/slow\"]\n",
    );
    assert_eq!(tx.config.pytest_args, ["--ignore=t/slow"]);
    assert!(
        tx.unmapped[0].1.contains("`-m unit` left out"),
        "{:?}",
        tx.unmapped
    );

    // setup.cfg: one item per line, commas included.
    let mut tx = Translation::default();
    translate_mutmut_key(
        "pytest_add_cli_args_test_selection",
        "\ntests\n--deselect=tests/test_a.py::test_x[1,2]",
        &mut tx,
    );
    assert_eq!(tx.config.tests, [PathBuf::from("tests")]);
    assert_eq!(
        tx.config.pytest_args,
        ["--deselect=tests/test_a.py::test_x[1,2]"]
    );
    assert!(tx.unmapped.is_empty(), "{:?}", tx.unmapped);
}

#[test]
fn mutmut_3_tests_dir_list_is_read_as_paths() {
    let tx = translate_table("tests_dir = [\"tests/\"]\n");
    assert_eq!(tx.config.tests, [PathBuf::from("tests/")]);
}

#[test]
fn mutmut_3_pytest_args_non_list_surfaces_manual_review() {
    // Bare string is malformed for a list-valued key; must surface
    // under manual review rather than silently dropping pytest config.
    let mut tx = Translation::default();
    translate_mutmut_key("pytest_add_cli_args", "\"-x -q\"", &mut tx);
    assert!(tx.config.pytest_args.is_empty());
    assert_eq!(tx.unmapped.len(), 1);
    assert_eq!(tx.unmapped[0].0, "pytest_add_cli_args");
}

#[test]
fn mutmut_unmapped_keys_surface_with_reason() {
    let mut tx = Translation::default();
    translate_mutmut_key("backup", "true", &mut tx);
    translate_mutmut_key("dict_synonyms", "[\"a\", \"b\"]", &mut tx);
    translate_mutmut_key("pre_mutation", "\"./reset.sh\"", &mut tx);
    translate_mutmut_key("nonsense_key", "1", &mut tx);
    let keys: Vec<&str> = tx.unmapped.iter().map(|(k, _)| k.as_str()).collect();
    assert!(keys.contains(&"backup"));
    assert!(keys.contains(&"dict_synonyms"));
    assert!(keys.contains(&"pre_mutation"));
    assert!(keys.contains(&"nonsense_key"));
}

#[test]
fn mutmut_3_runtime_keys_surface_specific_reasons_not_unknown() {
    let mut tx = Translation::default();
    for k in [
        "timeout_multiplier",
        "timeout_constant",
        "max_stack_depth",
        "debug",
        "use_setproctitle",
    ] {
        translate_mutmut_key(k, "1", &mut tx);
    }
    assert_eq!(tx.unmapped.len(), 5);
    assert!(tx.unmapped.iter().all(|(_, why)| !why.contains("unknown")));
    assert!(tx.unmapped[0].1.contains("timeout_factor"));
    assert!(tx.config.is_empty(), "notes only, no config written");
}

#[test]
fn mutmut_ci_scan_reports_translations_without_rewriting() {
    let tmp = tempdir().unwrap();
    let wf = tmp.path().join(".github/workflows");
    fs::create_dir_all(&wf).unwrap();
    let ci = "steps:\n  - run: mutmut run --max-children 4\n  - run: mutmut export-cicd-stats\n  - run: jq .survived mutants/mutmut-cicd-stats.json\n  - run: echo ok\n";
    fs::write(wf.join("ci.yml"), ci).unwrap();
    fs::write(wf.join("notes.txt"), "mutmut run\n").unwrap();
    fs::write(tmp.path().join(".gitignore"), "mutants/\nmutmut.log\n").unwrap();
    fs::write(
        tmp.path().join("Makefile"),
        "mut:\n\tuv run mutmut results\n\tuv run mutmut apply 3\n",
    )
    .unwrap();
    let mut notes = Vec::new();
    scan_mutmut_ci(tmp.path(), &mut notes);
    assert_eq!(notes.len(), 6, "{notes:#?}");
    assert!(notes[0].starts_with("Makefile:2:") && notes[0].contains("fermut results"));
    assert!(notes[1].starts_with("Makefile:3:") && notes[1].contains("show <id> --apply"));
    assert!(notes[2].starts_with(".gitignore:1:") && notes[2].contains(".fermut/"));
    assert!(notes[3].contains("ci.yml:2:") && notes[3].contains("--jobs"));
    assert!(notes[4].contains("ci.yml:3:") && notes[4].contains(".summary"));
    assert!(notes[5].contains("ci.yml:4:") && notes[5].contains(".summary"));
    assert_eq!(fs::read_to_string(wf.join("ci.yml")).unwrap(), ci);
}

#[test]
fn mutmut_several_source_paths_become_a_list() {
    let mut tx = Translation::default();
    translate_mutmut_key("source_paths", "[\"src/\", \"lib/\"]", &mut tx);
    translate_mutmut_key(
        "do_not_mutate",
        "[\"lib/gen/*\", \"src\", \"docs/*\"]",
        &mut tx,
    );
    normalize_excludes_against_source_root(&mut tx);
    let body = render_fermut_body(&tx.config);
    assert!(
        body.contains("source_root = [\"src/\", \"lib/\"]\n"),
        "{body}"
    );
    // Not cut to `gen/*`, which would match under `src/` too.
    assert_eq!(tx.config.exclude, ["lib/gen/*", "src", "docs/*"]);
    assert_eq!(tx.notes.len(), 2, "{:?}", tx.notes);
    assert!(tx.notes[0].contains("`src` equals source_root"));
    assert!(tx.notes[1].contains("`docs/*` does not sit under"));
}

#[test]
fn migrate_rewrites_pragmas_under_every_source_path() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("setup.cfg"),
        "[mutmut]\nsource_paths =\n    src/\n    lib/\n",
    )
    .unwrap();
    for d in ["src", "lib", "tools"] {
        fs::create_dir(root.join(d)).unwrap();
        fs::write(root.join(d).join("m.py"), "x = 1  # pragma: no mutate\n").unwrap();
    }
    migrate(MigrateOpts {
        source: MigrateSource::Mutmut,
        path: root.to_path_buf(),
        config: None,
        pyproject: false,
        dry_run: false,
        force: false,
        no_pragma_rewrite: false,
    })
    .unwrap();
    let rewritten = |d: &str| {
        !fs::read_to_string(root.join(d).join("m.py"))
            .unwrap()
            .contains("pragma")
    };
    assert!(rewritten("src") && rewritten("lib"));
    assert!(!rewritten("tools"));
}

#[test]
fn cosmic_ray_keys_translate() {
    let toml_src = r#"
[cosmic-ray]
module-path = "src/"
timeout = 60.0
test-command = "pytest -x -q"
excluded-modules = ["src/migrations/*"]

[cosmic-ray.distributor]
name = "local"

[cosmic-ray.cloning]
method = "copy"
"#;
    let root: toml::Value = toml::from_str(toml_src).unwrap();
    let cr = root.get("cosmic-ray").unwrap().as_table().unwrap();
    let mut tx = Translation::default();
    for (k, v) in cr {
        translate_cosmic_ray_key(k, v, &mut tx);
    }
    assert_eq!(tx.config.source_root, vec![PathBuf::from("src/")]);
    assert_eq!(tx.config.timeout, Some(60));
    assert_eq!(tx.config.runner, Some("pytest"));
    assert_eq!(tx.config.pytest_args, vec!["-x", "-q"]);
    assert_eq!(tx.config.isolation, Some("copy"));
    // Pre-normalization: pattern is preserved verbatim from cosmic-ray.
    assert_eq!(tx.config.exclude, vec!["src/migrations/*".to_string()]);
    assert!(!tx.unmapped.iter().any(|(k, _)| k == "excluded-modules"));
    assert!(tx.notes.iter().any(|n| n.contains("local")));
}

#[test]
fn cosmic_ray_excluded_modules_normalized_against_source_root() {
    // After the full-table walk, `excluded-modules` patterns are stripped
    // of their `source_root` prefix so they match what fermut expects
    // (globs relative to the collection root, not the project root).
    let toml_src = r#"
[cosmic-ray]
module-path = "src/"
excluded-modules = ["src/migrations/*", "src/legacy/**/*.py"]
"#;
    let project = tempdir().unwrap();
    let cfg = project.path().join("cosmic-ray.toml");
    fs::write(&cfg, toml_src).unwrap();
    let tx = translate_cosmic_ray(project.path(), Some(&cfg)).unwrap();
    assert_eq!(
        tx.config.exclude,
        vec!["migrations/*".to_string(), "legacy/**/*.py".to_string()]
    );
}

#[test]
fn cosmic_ray_excluded_modules_outside_source_root_warns() {
    // A pattern that doesn't sit under source_root is kept verbatim but
    // a note is emitted so the user knows fermut may not match it.
    let toml_src = r#"
[cosmic-ray]
module-path = "src/"
excluded-modules = ["vendor/*"]
"#;
    let project = tempdir().unwrap();
    let cfg = project.path().join("cosmic-ray.toml");
    fs::write(&cfg, toml_src).unwrap();
    let tx = translate_cosmic_ray(project.path(), Some(&cfg)).unwrap();
    assert_eq!(tx.config.exclude, vec!["vendor/*".to_string()]);
    assert!(tx
        .notes
        .iter()
        .any(|n| n.contains("does not sit under source_root")));
}

#[test]
fn cosmic_ray_excluded_modules_accepts_bare_string() {
    // cosmic-ray accepts either an array or a single string for
    // `excluded-modules`. Both shapes round-trip into `exclude`.
    let mut tx = Translation::default();
    tx.config.source_root = vec![PathBuf::from("src/")];
    let v = toml::Value::String("src/migrations/*".into());
    translate_cosmic_ray_key("excluded-modules", &v, &mut tx);
    normalize_excludes_against_source_root(&mut tx);
    assert_eq!(tx.config.exclude, vec!["migrations/*".to_string()]);
}

#[test]
fn cosmic_ray_celery_engine_surfaces_note() {
    let toml_src = r#"
[cosmic-ray]
module-path = "src/"

[cosmic-ray.execution-engine]
name = "celery4"
"#;
    let root: toml::Value = toml::from_str(toml_src).unwrap();
    let cr = root.get("cosmic-ray").unwrap().as_table().unwrap();
    let mut tx = Translation::default();
    for (k, v) in cr {
        translate_cosmic_ray_key(k, v, &mut tx);
    }
    assert!(tx.notes.iter().any(|n| n.contains("celery")));
}

#[test]
fn render_emits_only_set_keys() {
    let c = FermutConfig {
        source_root: vec![PathBuf::from("src")],
        tests: vec![PathBuf::from("tests")],
        runner: Some("pytest"),
        pytest_args: vec!["-x".into(), "-q".into()],
        timeout: Some(60),
        coverage: Some(PathBuf::from(".coverage")),
        isolation: Some("copy"),
        include: Vec::new(),
        exclude: vec!["migrations/**".into(), "legacy/*.py".into()],
        ignore_patterns: Vec::new(),
    };
    let body = render_fermut_body(&c);
    assert!(body.contains("source_root = \"src\""));
    assert!(body.contains("tests = \"tests\""));
    assert!(body.contains("runner = \"pytest\""));
    assert!(body.contains("pytest_args = [\"-x\", \"-q\"]"));
    assert!(body.contains("timeout = 60"));
    assert!(body.contains("coverage = \".coverage\""));
    assert!(body.contains("isolation = \"copy\""));
    assert!(body.contains("exclude = [\"migrations/**\", \"legacy/*.py\"]"));
}

#[test]
fn render_empty_config_is_empty_string() {
    let body = render_fermut_body(&FermutConfig::default());
    assert!(body.is_empty());
}

#[test]
fn pragma_rewrite_replaces_and_counts() {
    let tmp = tempdir().unwrap();
    let nested = tmp.path().join("pkg");
    fs::create_dir_all(&nested).unwrap();
    let a = nested.join("a.py");
    let b = nested.join("b.py");
    fs::write(&a, "x = 1  # pragma: no mutate\ny = 2\n").unwrap();
    fs::write(
        &b,
        "z = 3  # pragma: no mutate\nw = 4  # pragma: no mutate\n",
    )
    .unwrap();
    let touched = rewrite_pragmas(tmp.path(), false).unwrap();
    assert_eq!(touched.len(), 2);
    let by_path: BTreeMap<_, _> = touched.into_iter().collect();
    assert_eq!(by_path.get(&a).copied(), Some(1));
    assert_eq!(by_path.get(&b).copied(), Some(2));
    let after_a = fs::read_to_string(&a).unwrap();
    let after_b = fs::read_to_string(&b).unwrap();
    assert!(after_a.contains("# fermut: ignore"));
    assert!(!after_a.contains("# pragma: no mutate"));
    assert_eq!(after_b.matches("# fermut: ignore").count(), 2);
}

#[test]
fn pragma_rewrite_dry_run_does_not_touch_files() {
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("a.py");
    let original = "x = 1  # pragma: no mutate\n";
    fs::write(&p, original).unwrap();
    let touched = rewrite_pragmas(tmp.path(), true).unwrap();
    assert_eq!(touched.len(), 1);
    let now = fs::read_to_string(&p).unwrap();
    assert_eq!(now, original);
}

#[test]
fn migrate_pyproject_force_replaces_existing_tool_fermut() {
    // Regression: --force used to skip the duplicate-table guard but
    // never strip the old `[tool.fermut]`, leaving two headers and a
    // TOML the parser would reject on the next fermut invocation.
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("pyproject.toml");
    fs::write(
        &p,
        "[project]\nname = \"x\"\n\n\
             [tool.mutmut]\npaths_to_mutate = \"src/\"\ntests_dir = \"tests\"\n\n\
             [tool.fermut]\njobs = 2\n",
    )
    .unwrap();
    let opts = MigrateOpts {
        source: MigrateSource::Mutmut,
        path: tmp.path().to_path_buf(),
        config: None,
        pyproject: true,
        force: true,
        dry_run: false,
        no_pragma_rewrite: true,
    };
    migrate(opts).unwrap();
    let got = fs::read_to_string(&p).unwrap();
    assert_eq!(got.matches("[tool.fermut]").count(), 1);
    assert!(!got.contains("jobs = 2"));
    assert!(toml::from_str::<toml::Value>(&got).is_ok());
}

#[test]
fn pragma_rewrite_skips_non_py_and_hidden_dirs() {
    let tmp = tempdir().unwrap();
    let py = tmp.path().join("a.py");
    let txt = tmp.path().join("a.txt");
    fs::write(&py, "x = 1  # pragma: no mutate\n").unwrap();
    fs::write(&txt, "x = 1  # pragma: no mutate\n").unwrap();
    let hidden = tmp.path().join(".venv");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("c.py"), "y = 2  # pragma: no mutate\n").unwrap();
    let touched = rewrite_pragmas(tmp.path(), true).unwrap();
    let paths: Vec<PathBuf> = touched.into_iter().map(|(p, _)| p).collect();
    assert!(paths.contains(&py));
    assert!(!paths.iter().any(|p| p == &txt));
    assert!(!paths.iter().any(|p| p.starts_with(&hidden)));
}

fn opts(source: MigrateSource, path: &Path) -> MigrateOpts {
    MigrateOpts {
        source,
        path: path.to_path_buf(),
        config: None,
        pyproject: false,
        force: false,
        dry_run: false,
        no_pragma_rewrite: false,
    }
}

#[test]
fn migrate_mutmut_setup_cfg_writes_fermut_toml_and_rewrites_pragmas_under_source_root() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("setup.cfg"),
        "[mutmut]\npaths_to_mutate = src/\nbackup = False\n",
    )
    .unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    let inside = src.join("a.py");
    fs::write(&inside, "x = 1  # pragma: no mutate\n").unwrap();
    // Outside source_root: must not be rewritten.
    let outside = tmp.path().join("b.py");
    fs::write(&outside, "y = 1  # pragma: no mutate\n").unwrap();

    migrate(opts(MigrateSource::Mutmut, tmp.path())).unwrap();

    let cfg = fs::read_to_string(tmp.path().join("fermut.toml")).unwrap();
    assert!(cfg.contains("source_root = \"src/\""), "{cfg}");
    assert!(fs::read_to_string(&inside)
        .unwrap()
        .contains("# fermut: ignore"));
    assert!(fs::read_to_string(&outside)
        .unwrap()
        .contains("# pragma: no mutate"));
}

#[test]
fn migrate_dry_run_writes_nothing() {
    let tmp = tempdir().unwrap();
    let py = tmp.path().join("pyproject.toml");
    let original = "[tool.mutmut]\nunknown_knob = 1\n";
    fs::write(&py, original).unwrap();
    let src = tmp.path().join("a.py");
    fs::write(&src, "x = 1  # pragma: no mutate\n").unwrap();
    let mut o = opts(MigrateSource::Mutmut, tmp.path());
    o.dry_run = true;
    o.pyproject = true;
    migrate(o).unwrap();
    assert_eq!(fs::read_to_string(&py).unwrap(), original);
    assert!(fs::read_to_string(&src)
        .unwrap()
        .contains("# pragma: no mutate"));
    assert!(!tmp.path().join("fermut.toml").exists());
}

#[test]
fn migrate_cosmic_ray_writes_config() {
    let tmp = tempdir().unwrap();
    fs::write(
            tmp.path().join("cosmic-ray.toml"),
            "[cosmic-ray]\nmodule-path = \"src\"\ntimeout = 10\n\n[cosmic-ray.distributor]\nname = \"http\"\n",
        )
        .unwrap();
    migrate(opts(MigrateSource::CosmicRay, tmp.path())).unwrap();
    let cfg = fs::read_to_string(tmp.path().join("fermut.toml")).unwrap();
    assert!(cfg.contains("source_root = \"src\""));
    assert!(cfg.contains("timeout = 10"));
}

#[test]
fn migrate_errors_when_no_config_found() {
    let tmp = tempdir().unwrap();
    let err = migrate(opts(MigrateSource::Mutmut, tmp.path())).unwrap_err();
    assert!(err.to_string().contains("no mutmut config"), "{err}");
    let err = migrate(opts(MigrateSource::CosmicRay, tmp.path())).unwrap_err();
    assert!(err.to_string().contains("no cosmic-ray.toml"), "{err}");
}

#[test]
fn find_mutmut_table_falls_through_pyproject_without_tool_mutmut_to_setup_cfg() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("pyproject.toml"),
        "[project]\nname = \"x\"\n",
    )
    .unwrap();
    fs::write(tmp.path().join("setup.cfg"), "[mutmut]\ntests_dir = t\n").unwrap();
    let (p, tbl) = find_mutmut_table(tmp.path()).unwrap();
    assert_eq!(p, tmp.path().join("setup.cfg"));
    assert_eq!(tbl.get("tests_dir").map(String::as_str), Some("t"));
    // setup.cfg without a [mutmut] section → error.
    fs::write(tmp.path().join("setup.cfg"), "[other]\nx = 1\n").unwrap();
    assert!(find_mutmut_table(tmp.path()).is_err());
}

#[test]
fn load_table_at_reads_tool_mutmut_flat_toml_and_ini() {
    let tmp = tempdir().unwrap();
    let nested = tmp.path().join("nested.toml");
    fs::write(&nested, "[tool.mutmut]\ntests_dir = \"t\"\n").unwrap();
    let (_, tbl) = load_table_at(&nested).unwrap();
    assert_eq!(tbl.get("tests_dir").map(String::as_str), Some("\"t\""));

    let flat = tmp.path().join("flat.toml");
    fs::write(&flat, "tests_dir = \"t\"\n").unwrap();
    assert!(load_table_at(&flat).unwrap().1.contains_key("tests_dir"));

    let ini = tmp.path().join("setup.cfg");
    fs::write(&ini, "[mutmut]\ntests_dir: t\n").unwrap();
    assert_eq!(
        load_table_at(&ini)
            .unwrap()
            .1
            .get("tests_dir")
            .map(String::as_str),
        Some("t")
    );

    let bad = tmp.path().join("bad.cfg");
    fs::write(&bad, "[other]\n= = =\n").unwrap();
    assert!(load_table_at(&bad).is_err());
    assert!(load_table_at(&tmp.path().join("missing")).is_err());
}

#[test]
fn translate_cosmic_ray_rejects_file_without_cosmic_ray_table() {
    let tmp = tempdir().unwrap();
    let cfg = tmp.path().join("cr.toml");
    fs::write(&cfg, "[other]\nx = 1\n").unwrap();
    let err = translate_cosmic_ray(tmp.path(), Some(&cfg)).unwrap_err();
    assert!(err.to_string().contains("no [cosmic-ray] table"), "{err}");
}

#[test]
fn normalize_excludes_handles_equal_prefix_and_missing_root() {
    let mut tx = Translation::default();
    tx.config.exclude = vec!["src".into()];
    normalize_excludes_against_source_root(&mut tx);
    assert_eq!(tx.config.exclude, vec!["src"]); // no source_root: untouched
    assert!(tx.notes.is_empty());

    tx.config.source_root = vec![PathBuf::from("/")];
    normalize_excludes_against_source_root(&mut tx);
    assert!(tx.notes.is_empty()); // empty prefix: bail

    tx.config.source_root = vec![PathBuf::from("src/")];
    normalize_excludes_against_source_root(&mut tx);
    assert!(tx.notes.iter().any(|n| n.contains("equals source_root")));
}

#[test]
fn cosmic_ray_misc_keys() {
    let mut tx = Translation::default();
    let tbl = |s: &str| -> toml::Value { toml::from_str(s).unwrap() };
    translate_cosmic_ray_key("timeout", &toml::Value::Integer(7), &mut tx);
    assert_eq!(tx.config.timeout, Some(7));
    translate_cosmic_ray_key("timeout", &toml::Value::Integer(-3), &mut tx);
    assert_eq!(tx.config.timeout, Some(0));
    translate_cosmic_ray_key("timeout", &toml::Value::Float(1.2), &mut tx);
    assert_eq!(tx.config.timeout, Some(2));

    translate_cosmic_ray_key("distributor", &tbl("name = \"http\""), &mut tx);
    assert!(tx.notes.last().unwrap().contains("`http`"));
    translate_cosmic_ray_key("execution-engine", &tbl("name = \"local\""), &mut tx);
    assert!(tx.notes.last().unwrap().contains("local"));
    translate_cosmic_ray_key("execution-engine", &tbl("x = 1"), &mut tx);
    assert!(tx.notes.last().unwrap().contains("(unset)"));

    for (method, want) in [
        ("symlink", "hardlink"),
        ("hardlink", "hardlink"),
        ("weird", "auto"),
    ] {
        translate_cosmic_ray_key("cloning", &tbl(&format!("method = \"{method}\"")), &mut tx);
        assert_eq!(tx.config.isolation, Some(want));
    }
    translate_cosmic_ray_key("cloning", &tbl("x = 1"), &mut tx);
    assert_eq!(tx.config.isolation, Some("copy"));

    for k in ["python-version", "interceptors", "badge", "mystery"] {
        translate_cosmic_ray_key(k, &toml::Value::Boolean(true), &mut tx);
    }
    let keys: Vec<&str> = tx.unmapped.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["python-version", "interceptors", "badge", "mystery"]);
    assert!(tx.unmapped[3].1.contains("true"));
}

#[test]
fn mutmut_misc_keys() {
    let mut tx = Translation::default();
    translate_mutmut_key("use-coverage", "false", &mut tx);
    assert!(tx.config.coverage.is_none());
    for k in ["also_copy", "simple_output", "mypy", "post_mutation"] {
        translate_mutmut_key(k, "x", &mut tx);
    }
    let keys: Vec<&str> = tx.unmapped.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        keys,
        ["also_copy", "simple_output", "mypy", "post_mutation"]
    );
}

#[test]
fn ini_parser_folds_continuation_lines() {
    let text = "[mutmut]\npaths_to_mutate =\n    src/\n    lib/\n";
    let tbl = parse_ini_section(text, "mutmut").unwrap();
    assert_eq!(
        tbl.get("paths_to_mutate").map(String::as_str),
        Some("\nsrc/\nlib/")
    );
}

#[test]
fn path_helpers_edge_cases() {
    let paths = |raw: &str| {
        let list = path_list(raw).into_iter();
        list.map(|p| p.display().to_string()).collect::<Vec<_>>()
    };
    for none in ["[1, 2]", "[not toml", "\"\"", "[]"] {
        assert!(paths(none).is_empty(), "{none}");
    }
    assert_eq!(paths("'src'"), ["src"]);
    for two in ["[\"a\", \"b\"]", "\"a, b\"", "a,\nb", "\na\nb"] {
        assert_eq!(paths(two), ["a", "b"], "{two}");
    }
    assert_eq!(parse_string_list("[1]"), None);
    assert_eq!(as_bool("off"), Some(false));
    assert_eq!(as_bool("maybe"), None);
}

#[test]
fn migrate_args_convert_to_opts() {
    let a = MigrateArgs {
        from: crate::cli::MigrateSourceCli::CosmicRay,
        path: PathBuf::from("p"),
        config: Some(PathBuf::from("c")),
        pyproject: true,
        force: true,
        dry_run: true,
        no_pragma_rewrite: true,
    };
    let o: MigrateOpts = a.into();
    assert_eq!(o.source, MigrateSource::CosmicRay);
    assert_eq!(o.config, Some(PathBuf::from("c")));
    assert!(o.pyproject && o.force && o.dry_run && o.no_pragma_rewrite);
}

#[test]
fn migrate_mutmut_setup_cfg_dry_run_writes_nothing() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("setup.cfg"),
        "[mutmut]\npaths_to_mutate = src/\nbackup = False\n",
    )
    .unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    let py = src.join("a.py");
    let original = "x = 1  # pragma: no mutate\n";
    fs::write(&py, original).unwrap();
    let mut o = opts(MigrateSource::Mutmut, tmp.path());
    o.dry_run = true;
    o.pyproject = true;
    migrate(o).unwrap();
    assert!(!tmp.path().join("fermut.toml").exists());
    assert!(!tmp.path().join("pyproject.toml").exists());
    assert_eq!(fs::read_to_string(&py).unwrap(), original);
}

#[test]
fn migrate_mutmut_writes_fermut_toml_and_rewrites_pragmas() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("pyproject.toml"),
        "[tool.mutmut]\npaths_to_mutate = \"src/\"\n",
    )
    .unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    let py = src.join("a.py");
    fs::write(&py, "x = 1  # pragma: no mutate\n").unwrap();
    migrate(opts(MigrateSource::Mutmut, tmp.path())).unwrap();
    let cfg = fs::read_to_string(tmp.path().join("fermut.toml")).unwrap();
    assert!(cfg.contains("source_root = \"src/\""));
    assert_eq!(
        fs::read_to_string(&py).unwrap(),
        "x = 1  # fermut: ignore\n"
    );
}

#[test]
fn migrate_mutmut_empty_table_and_absolute_source_root() {
    // Empty translation path + absolute source_root scan + no markers.
    let tmp = tempdir().unwrap();
    let cfg = tmp.path().join("m.toml");
    fs::write(&cfg, "[tool.mutmut]\n").unwrap();
    let mut o = opts(MigrateSource::Mutmut, tmp.path());
    o.config = Some(cfg);
    migrate(o).unwrap();
    assert_eq!(
        fs::read_to_string(tmp.path().join("fermut.toml")).unwrap(),
        ""
    );

    let abs = tmp.path().join("abs");
    fs::create_dir(&abs).unwrap();
    fs::write(abs.join("b.py"), "y = 2  # pragma: no mutate\n").unwrap();
    let cfg2 = tmp.path().join("m2.toml");
    fs::write(
        &cfg2,
        format!("paths_to_mutate = {:?}\n", abs.display().to_string()),
    )
    .unwrap();
    let mut o = opts(MigrateSource::Mutmut, tmp.path());
    o.config = Some(cfg2);
    o.force = true;
    migrate(o).unwrap();
    assert!(fs::read_to_string(abs.join("b.py"))
        .unwrap()
        .contains("# fermut: ignore"));
}

#[test]
fn migrate_cosmic_ray_writes_config_and_skips_pragmas() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("cosmic-ray.toml"),
        "[cosmic-ray]\nmodule-path = \"src\"\ntimeout = 30\nbadge = 1\n",
    )
    .unwrap();
    let py = tmp.path().join("a.py");
    fs::write(&py, "x = 1  # pragma: no mutate\n").unwrap();
    migrate(opts(MigrateSource::CosmicRay, tmp.path())).unwrap();
    let cfg = fs::read_to_string(tmp.path().join("fermut.toml")).unwrap();
    assert!(cfg.contains("source_root = \"src\""));
    assert!(cfg.contains("timeout = 30"));
    // cosmic-ray never touches pragmas.
    assert!(fs::read_to_string(&py)
        .unwrap()
        .contains("# pragma: no mutate"));
    assert_eq!(MigrateSource::CosmicRay.label(), "cosmic-ray");
}

#[test]
fn missing_configs_error_with_hint() {
    let tmp = tempdir().unwrap();
    // pyproject without [tool.mutmut], setup.cfg without [mutmut].
    fs::write(
        tmp.path().join("pyproject.toml"),
        "[project]\nname = \"x\"\n",
    )
    .unwrap();
    fs::write(tmp.path().join("setup.cfg"), "[flake8]\nx = 1\n").unwrap();
    let err = find_mutmut_table(tmp.path()).unwrap_err().to_string();
    assert!(err.contains("no mutmut config found"));
    assert!(err.contains("--config"));

    let err = translate_cosmic_ray(tmp.path(), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no cosmic-ray.toml"));

    let cfg = tmp.path().join("cosmic-ray.toml");
    fs::write(&cfg, "[other]\nx = 1\n").unwrap();
    let err = translate_cosmic_ray(tmp.path(), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("has no [cosmic-ray] table"));
}

#[test]
fn load_table_at_ini_fallback_and_parse_error() {
    let tmp = tempdir().unwrap();
    let ini = tmp.path().join("setup.cfg");
    fs::write(&ini, "[mutmut]\npaths_to_mutate: src/\n").unwrap();
    let (p, tbl) = load_table_at(&ini).unwrap();
    assert_eq!(p, ini);
    assert_eq!(tbl.get("paths_to_mutate").map(String::as_str), Some("src/"));

    let junk = tmp.path().join("junk.cfg");
    fs::write(&junk, "[[[ not toml\n").unwrap();
    let err = load_table_at(&junk).unwrap_err().to_string();
    assert!(err.contains("could not parse"));

    assert!(load_table_at(&tmp.path().join("missing.toml")).is_err());
}

#[test]
fn find_mutmut_table_reads_setup_cfg() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("setup.cfg"),
        "[mutmut]\npaths_to_mutate = src/\n",
    )
    .unwrap();
    let (p, tbl) = find_mutmut_table(tmp.path()).unwrap();
    assert_eq!(p, tmp.path().join("setup.cfg"));
    assert_eq!(tbl.get("paths_to_mutate").map(String::as_str), Some("src/"));
}

#[test]
fn mutmut_list_keys_read_the_setup_cfg_form() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("setup.cfg"),
        r#"[mutmut]
only_mutate =
    src/a/*
    src/b.py
do_not_mutate = src/gen.py
do_not_mutate_patterns =
    [a-z]+\.debug\(
    log\("x", 1\)
pytest_add_cli_args =
    -k
    not "slow"
"#,
    )
    .unwrap();
    let tx = super::mutmut::translate_mutmut(tmp.path(), None).unwrap();
    assert!(tx.unmapped.is_empty(), "{:?}", tx.unmapped);
    // Through the rendered config, so quoting is checked too.
    let body: toml::Table = toml::from_str(&render_fermut_body(&tx.config)).unwrap();
    let list = |k: &str| -> Vec<&str> {
        let items = body[k].as_array().unwrap();
        items.iter().map(|v| v.as_str().unwrap()).collect()
    };
    assert_eq!(list("include"), ["src/a/*", "src/b.py"]);
    assert_eq!(list("exclude"), ["src/gen.py"]);
    assert_eq!(
        list("ignore_patterns"),
        [r"[a-z]+\.debug\(", r#"log\("x", 1\)"#]
    );
    assert_eq!(list("pytest_args"), ["-k", r#"not "slow""#]);
}

#[test]
fn mutmut_remaining_keys_translate_or_surface() {
    let mut tx = Translation::default();
    translate_mutmut_key("do_not_mutate", "\"x\"", &mut tx);
    translate_mutmut_key("do_not_mutate_patterns", "\"y\"", &mut tx);
    translate_mutmut_key("only_mutate", "[1]", &mut tx);
    translate_mutmut_key("also_copy", "[\"b\"]", &mut tx);
    translate_mutmut_key("simple_output", "true", &mut tx);
    translate_mutmut_key("runner", "\"make test\"", &mut tx);
    translate_mutmut_key("use_coverage", "false", &mut tx);
    translate_mutmut_key("mutate_only_covered_lines", "maybe", &mut tx);
    let keys: Vec<&str> = tx.unmapped.iter().map(|(k, _)| k.as_str()).collect();
    for k in [
        "do_not_mutate",
        "do_not_mutate_patterns",
        "only_mutate",
        "also_copy",
        "simple_output",
        "runner",
    ] {
        assert!(keys.contains(&k), "{k} missing from {keys:?}");
    }
    assert!(tx.config.coverage.is_none());
    assert!(tx.config.exclude.is_empty());
    assert!(tx.config.ignore_patterns.is_empty());
}

#[test]
fn cosmic_ray_remaining_keys() {
    let toml_src = r#"
[cosmic-ray]
timeout = 7
python-version = "3.12"
interceptors = ["spor"]
badge = { label = "m" }
mystery = 1

[cosmic-ray.distributor]
name = "http"

[cosmic-ray.cloning]
method = "git"
"#;
    let root: toml::Value = toml::from_str(toml_src).unwrap();
    let cr = root.get("cosmic-ray").unwrap().as_table().unwrap();
    let mut tx = Translation::default();
    for (k, v) in cr {
        translate_cosmic_ray_key(k, v, &mut tx);
    }
    assert_eq!(tx.config.timeout, Some(7));
    assert_eq!(tx.config.isolation, Some("auto"));
    let keys: Vec<&str> = tx.unmapped.iter().map(|(k, _)| k.as_str()).collect();
    for k in ["python-version", "interceptors", "badge", "mystery"] {
        assert!(keys.contains(&k), "{k} missing from {keys:?}");
    }
    assert!(tx.notes.iter().any(|n| n.contains("--shard i/n")));

    let mut tx = Translation::default();
    let local = toml::Value::try_from(BTreeMap::from([("name", "local")])).unwrap();
    let other = toml::Value::try_from(BTreeMap::from([("name", "process")])).unwrap();
    let sym = toml::Value::try_from(BTreeMap::from([("method", "symlink")])).unwrap();
    translate_cosmic_ray_key("execution-engine", &local, &mut tx);
    translate_cosmic_ray_key("execution-engine", &other, &mut tx);
    translate_cosmic_ray_key("cloning", &sym, &mut tx);
    assert!(tx
        .notes
        .iter()
        .any(|n| n.contains("runs locally by default")));
    assert!(tx.notes.iter().any(|n| n.contains("`process`")));
    assert_eq!(tx.config.isolation, Some("hardlink"));
}

#[test]
fn normalize_excludes_edge_cases() {
    // Empty prefix → untouched, no notes.
    let mut tx = Translation::default();
    tx.config.source_root = vec![PathBuf::from("/")];
    tx.config.exclude = vec!["a/*".into()];
    normalize_excludes_against_source_root(&mut tx);
    assert_eq!(tx.config.exclude, vec!["a/*".to_string()]);
    assert!(tx.notes.is_empty());

    // Pattern equal to source_root → warning; prefix-but-not-dir → silent.
    let mut tx = Translation::default();
    tx.config.source_root = vec![PathBuf::from("src")];
    tx.config.exclude = vec!["src".into(), "src2/*".into()];
    normalize_excludes_against_source_root(&mut tx);
    assert_eq!(tx.notes.len(), 1);
    assert!(tx.notes[0].contains("equals source_root"));
}

#[test]
fn is_empty_tracks_every_field() {
    let mut c = FermutConfig::default();
    assert!(c.is_empty());
    c.ignore_patterns.push("x".into());
    assert!(!c.is_empty());
    let c = FermutConfig {
        isolation: Some("copy"),
        ..Default::default()
    };
    assert!(!c.is_empty());
    let c = FermutConfig {
        exclude: vec!["x".into()],
        ..Default::default()
    };
    assert!(!c.is_empty());
}

#[test]
fn pragma_rewrite_missing_root_and_unreadable_files() {
    let tmp = tempdir().unwrap();
    assert!(rewrite_pragmas(&tmp.path().join("nope"), false)
        .unwrap()
        .is_empty());
    fs::write(tmp.path().join("bin.py"), [0xff, 0xfe, 0x00]).unwrap();
    fs::write(tmp.path().join("plain.py"), "x = 1\n").unwrap();
    assert!(rewrite_pragmas(tmp.path(), false).unwrap().is_empty());
}

#[test]
fn ini_continuation_lines_fold_into_value() {
    let text = "[mutmut]\npaths_to_mutate =\n    src/,\n    lib/\n";
    let tbl = parse_ini_section(text, "mutmut").unwrap();
    assert_eq!(
        tbl.get("paths_to_mutate").map(String::as_str),
        Some("\nsrc/,\nlib/")
    );
}

/// Bytes `read_to_string` rejects (not UTF-8) — a file that exists but
/// can't be read as text.
const NOT_UTF8: &[u8] = &[0xff, 0xfe, 0xfd];

#[test]
fn find_mutmut_table_surfaces_read_and_parse_errors() {
    let tmp = tempdir().unwrap();
    let pyproject = tmp.path().join("pyproject.toml");
    fs::write(&pyproject, NOT_UTF8).unwrap();
    let err = format!("{:#}", find_mutmut_table(tmp.path()).unwrap_err());
    assert!(
        err.contains("reading") && err.contains("pyproject.toml"),
        "{err}"
    );

    fs::write(&pyproject, "[[[ not toml\n").unwrap();
    let err = format!("{:#}", find_mutmut_table(tmp.path()).unwrap_err());
    assert!(
        err.contains("parsing") && err.contains("pyproject.toml"),
        "{err}"
    );

    fs::remove_file(&pyproject).unwrap();
    fs::write(tmp.path().join("setup.cfg"), NOT_UTF8).unwrap();
    let err = format!("{:#}", find_mutmut_table(tmp.path()).unwrap_err());
    assert!(
        err.contains("reading") && err.contains("setup.cfg"),
        "{err}"
    );
}

#[test]
fn translate_cosmic_ray_surfaces_read_and_parse_errors() {
    let tmp = tempdir().unwrap();
    let cfg = tmp.path().join("cr.toml");
    fs::write(&cfg, NOT_UTF8).unwrap();
    let err = format!(
        "{:#}",
        translate_cosmic_ray(tmp.path(), Some(&cfg)).unwrap_err()
    );
    assert!(err.contains("reading") && err.contains("cr.toml"), "{err}");

    fs::write(&cfg, "[[[ not toml\n").unwrap();
    let err = format!(
        "{:#}",
        translate_cosmic_ray(tmp.path(), Some(&cfg)).unwrap_err()
    );
    assert!(err.contains("parsing") && err.contains("cr.toml"), "{err}");
}
