use super::*;
use tempfile::tempdir;

#[test]
fn classify_repo_size() {
    assert_eq!(RepoSize::classify(10), RepoSize::Small);
    assert_eq!(RepoSize::classify(200), RepoSize::Medium);
    assert_eq!(RepoSize::classify(10_000), RepoSize::Large);
    assert!(RepoSize::Small.recommended_ops().is_none());
    assert!(RepoSize::Large.recommended_ops().is_some());
}

#[test]
fn detect_walks_up_to_pyproject() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
    let nested = tmp.path().join("a/b/c");
    fs::create_dir_all(&nested).unwrap();
    let root = find_project_root(&nested);
    assert_eq!(
        root.canonicalize().unwrap(),
        tmp.path().canonicalize().unwrap()
    );
}

// pytest installed only in the project's `.venv` (not activated, not on
// PATH) must still pick the pytest runner — `doctor` and `run` find it
// there, so a `unittest` pick would fail with "no tests collected".
#[cfg(unix)]
#[test]
fn detect_finds_pytest_in_unactivated_dot_venv() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("pyproject.toml"),
        "[project]\nname = \"x\"\n",
    )
    .unwrap();
    let bin = tmp.path().join(".venv/bin");
    fs::create_dir_all(&bin).unwrap();
    for name in ["python", "pytest"] {
        let p = bin.join(name);
        fs::write(&p, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // VIRTUAL_ENV wins over `.venv` discovery.
    if std::env::var_os("VIRTUAL_ENV").is_none() {
        assert_eq!(detect(tmp.path()).unwrap().runner, "pytest");
    }
}

// Without a `ty` binary the embedded checker still makes the filter
// available, unless FERMUT_TY_EMBEDDED=0.
#[test]
fn detect_ty_available_via_binary_or_embedded_checker() {
    let tmp = tempdir().unwrap();
    let binary = resolve_tool("ty", tmp.path()).is_some();
    let embedded = !crate::filter::ty::env_disables_embedded();
    assert_eq!(detect(tmp.path()).unwrap().ty_available, binary || embedded);
}

#[test]
fn detect_prefers_src_dir() {
    let tmp = tempdir().unwrap();
    fs::create_dir(tmp.path().join("src")).unwrap();
    assert_eq!(detect_source_root(tmp.path()), tmp.path().join("src"));
}

#[test]
fn detect_falls_back_to_package_dir() {
    let tmp = tempdir().unwrap();
    let pkg = tmp.path().join("mypkg");
    fs::create_dir(&pkg).unwrap();
    fs::write(pkg.join("__init__.py"), "").unwrap();
    assert_eq!(detect_source_root(tmp.path()), pkg);
}

#[test]
fn detect_source_root_skips_tests_package() {
    // Project with `tests/__init__.py` alongside the real package must
    // never resolve to the test tree, regardless of `read_dir` order.
    let tmp = tempdir().unwrap();
    let tests = tmp.path().join("tests");
    let pkg = tmp.path().join("mypkg");
    fs::create_dir(&tests).unwrap();
    fs::create_dir(&pkg).unwrap();
    fs::write(tests.join("__init__.py"), "").unwrap();
    fs::write(pkg.join("__init__.py"), "").unwrap();
    assert_eq!(detect_source_root(tmp.path()), pkg);
}

#[test]
fn detect_source_root_is_deterministic_across_packages() {
    // Two real package dirs: sorted order picks the lexicographically
    // first one, every run, on every filesystem.
    let tmp = tempdir().unwrap();
    let a = tmp.path().join("aaa_pkg");
    let z = tmp.path().join("zzz_pkg");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&z).unwrap();
    fs::write(a.join("__init__.py"), "").unwrap();
    fs::write(z.join("__init__.py"), "").unwrap();
    assert_eq!(detect_source_root(tmp.path()), a);
}

fn fake_detection() -> Detection {
    Detection {
        project_root: PathBuf::from("/proj"),
        source_root: PathBuf::from("/proj/src"),
        tests: Some(PathBuf::from("/proj/tests")),
        runner: "pytest",
        ty_available: true,
        coverage: CoverageDetection::Absent,
        hypothesis: true,
        package_manager: PackageManager::Pip,
        py_file_count: 10,
    }
}

#[test]
fn render_config_emits_expected_keys() {
    let body = render_config(&fake_detection(), false, None);
    assert!(body.contains("source_root = \"src\""));
    assert!(body.contains("tests = \"tests\""));
    assert!(body.contains("runner = \"pytest\""));
    assert!(body.contains("ty_filter = true"));
    assert!(!body.contains("ops = ["));
    assert!(!body.contains("coverage = "));
    assert!(!body.contains("fermut profile:"));
}

#[test]
fn render_config_uses_dot_when_source_root_equals_project_root() {
    // Fallback case: no `src/`, no top-level package — source_root ==
    // project_root. Must serialize as "." not "".
    let mut d = fake_detection();
    d.source_root = d.project_root.clone();
    let body = render_config(&d, false, None);
    assert!(body.contains("source_root = \".\""));
    assert!(!body.contains("source_root = \"\""));
}

#[test]

fn render_config_wires_coverage_when_requested() {
    let body = render_config(&fake_detection(), true, None);
    assert!(body.contains("coverage = \".coverage\""));
}

#[test]
fn render_config_adds_op_subset_for_large_repos() {
    let mut d = fake_detection();
    d.tests = None;
    d.runner = "unittest";
    d.ty_available = false;
    d.py_file_count = 5_000;
    let body = render_config(&d, false, None);
    for op in PR_GATE_OPS {
        assert!(body.contains(&format!("\"{op}\"")), "missing {op}");
    }
    assert!(!body.contains("tests = "));
}

#[test]
fn render_config_pr_gate_profile() {
    let body = render_config(&fake_detection(), false, Some(Profile::PrGate));
    assert!(body.contains("# fermut profile: pr-gate"));
    assert!(body.contains("diff_only = \"main\""));
    assert!(body.contains("coverage = \".coverage\""));
    assert!(body.contains("hypothesis_seed = 12345"));
    assert!(body.contains("timeout = 15"));
    assert!(body.contains("ops = [\"arith-op-swap\""));
}

#[test]
fn render_config_nightly_profile() {
    let body = render_config(&fake_detection(), false, Some(Profile::Nightly));
    assert!(body.contains("experimental = true"));
    assert!(body.contains("timeout = 60"));
    assert!(!body.contains("ops = ["));
    assert!(!body.contains("diff_only"));
    assert!(!body.contains("coverage = "));
}

#[test]
fn render_config_local_profile() {
    let body = render_config(&fake_detection(), false, Some(Profile::Local));
    assert!(body.contains("sample = 0.25"));
    assert!(body.contains("sample_seed = 0"));
    assert!(body.contains("timeout = 15"));
    assert!(!body.contains("coverage = "));
}

#[test]
fn render_config_library_profile() {
    let body = render_config(&fake_detection(), false, Some(Profile::Library));
    assert!(body.contains("experimental = false"));
    assert!(body.contains("hypothesis_seed = 12345"));
    assert!(body.contains("timeout = 30"));
}

#[test]
fn profiles_skip_hypothesis_seed_without_hypothesis() {
    let mut d = fake_detection();
    d.hypothesis = false;
    for p in [Profile::PrGate, Profile::Library] {
        assert!(!render_config(&d, false, Some(p)).contains("hypothesis_seed"));
    }
}

#[test]
fn pr_gate_profile_forces_coverage_even_without_detection() {
    // Detection says coverage absent, no --with-coverage; profile should
    // still wire it because the pr-gate scenario depends on it.
    let mut d = fake_detection();
    d.coverage = CoverageDetection::Absent;
    let body = render_config(&d, false, Some(Profile::PrGate));
    assert!(body.contains("coverage = \".coverage\""));
}

#[test]
fn nightly_profile_drops_coverage_even_when_detected() {
    // Nightly explicitly clears coverage even when detected, because the
    // nightly scenario wants a full sweep over the whole repo.
    let mut d = fake_detection();
    d.coverage = CoverageDetection::Present;
    let body = render_config(&d, true, Some(Profile::Nightly));
    assert!(!body.contains("coverage = "));
}

#[test]
fn profile_parse_round_trip() {
    for p in Profile::ALL {
        assert_eq!(Profile::parse(p.name()), Some(*p));
    }
    assert_eq!(Profile::parse("nonsense"), None);
}

#[test]
fn detect_coverage_from_pyproject_dep() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("pyproject.toml"),
        "[project]\ndependencies = [\"coverage\"]\n",
    )
    .unwrap();
    assert_eq!(detect_coverage(tmp.path()), CoverageDetection::Present);
}

#[test]
fn detect_coverage_from_pytest_cov_in_lockfile() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
    fs::write(tmp.path().join("uv.lock"), "name = \"pytest-cov\"\n").unwrap();
    assert_eq!(detect_coverage(tmp.path()), CoverageDetection::Present);
}

#[test]
fn detect_coverage_from_coveragerc() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join(".coveragerc"), "[run]\n").unwrap();
    assert_eq!(detect_coverage(tmp.path()), CoverageDetection::Present);
}

#[test]
fn detect_coverage_absent_when_nothing_matches() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("pyproject.toml"),
        "[project]\nname = \"x\"\n",
    )
    .unwrap();
    // Pin the PATH branch to false so the result reflects only the
    // project-level signals, not whatever happens to be installed.
    assert_eq!(
        detect_coverage_impl(tmp.path(), false),
        CoverageDetection::Absent
    );
}

#[test]
fn detect_coverage_present_when_only_on_path() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("pyproject.toml"),
        "[project]\nname = \"x\"\n",
    )
    .unwrap();
    assert_eq!(
        detect_coverage_impl(tmp.path(), true),
        CoverageDetection::Present
    );
}

#[test]
fn detect_package_manager_prefers_uv_lock() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("uv.lock"), "").unwrap();
    assert_eq!(detect_package_manager(tmp.path()), PackageManager::Uv);
}

#[test]
fn detect_package_manager_falls_back_to_pip() {
    let tmp = tempdir().unwrap();
    assert_eq!(detect_package_manager(tmp.path()), PackageManager::Pip);
}

#[test]
fn install_coverage_cmd_per_manager() {
    assert!(PackageManager::Uv.install_coverage_cmd().starts_with("uv "));
    assert!(PackageManager::Poetry
        .install_coverage_cmd()
        .starts_with("poetry "));
    assert!(PackageManager::Pdm
        .install_coverage_cmd()
        .starts_with("pdm "));
    assert!(PackageManager::Pipenv
        .install_coverage_cmd()
        .starts_with("pipenv "));
    assert!(PackageManager::Pip
        .install_coverage_cmd()
        .starts_with("pip "));
}

#[test]
fn write_fermut_toml_refuses_overwrite_without_force() {
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("fermut.toml");
    fs::write(&p, "existing").unwrap();
    assert!(write_fermut_toml(&p, "new", false).is_err());
    write_fermut_toml(&p, "new", true).unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "new");
}

#[test]
fn write_pyproject_appends_to_clean_file() {
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("pyproject.toml");
    fs::write(&p, "[project]\nname = \"x\"\n").unwrap();
    write_pyproject(&p, "jobs = 4\n", false).unwrap();
    let got = fs::read_to_string(&p).unwrap();
    assert!(got.contains("[project]"));
    assert!(got.contains("[tool.fermut]"));
    assert!(got.contains("jobs = 4"));
}

#[test]
fn write_pyproject_refuses_existing_tool_fermut_without_force() {
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("pyproject.toml");
    fs::write(&p, "[tool.fermut]\njobs = 2\n").unwrap();
    assert!(write_pyproject(&p, "jobs = 4\n", false).is_err());
}

#[test]
fn write_pyproject_force_strips_nested_subtables() {
    // [tool.fermut.operators] must be removed too, otherwise --force
    // leaves an orphaned subtable above the freshly appended block.
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("pyproject.toml");
    fs::write(
        &p,
        "[project]\nname = \"x\"\n\n\
             [tool.fermut]\njobs = 2\n\n\
             [tool.fermut.operators]\nenabled = [\"a\"]\n\n\
             [tool.other]\nk = 1\n",
    )
    .unwrap();
    write_pyproject(&p, "jobs = 8\n", true).unwrap();
    let got = fs::read_to_string(&p).unwrap();
    assert!(got.contains("[project]"));
    assert!(got.contains("[tool.other]"));
    assert!(got.contains("jobs = 8"));
    assert!(!got.contains("[tool.fermut.operators]"));
    assert!(!got.contains("enabled = [\"a\"]"));
    assert!(!got.contains("jobs = 2"));
    // Exactly one [tool.fermut] header — the appended one.
    assert_eq!(got.matches("[tool.fermut]").count(), 1);
}

#[test]
fn write_pyproject_force_replaces_existing_block() {
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("pyproject.toml");
    fs::write(
        &p,
        "[project]\nname = \"x\"\n\n[tool.fermut]\njobs = 2\n\n[tool.other]\nk = 1\n",
    )
    .unwrap();
    write_pyproject(&p, "jobs = 8\n", true).unwrap();
    let got = fs::read_to_string(&p).unwrap();
    assert!(got.contains("[project]"));
    assert!(got.contains("[tool.other]"));
    assert!(got.contains("jobs = 8"));
    assert!(!got.contains("jobs = 2"));
}

#[test]
fn is_toml_table_header_accepts_trailing_comment() {
    assert!(is_toml_table_header("[tool.other]"));
    assert!(is_toml_table_header("[tool.other]  # ours"));
    assert!(is_toml_table_header("  [tool.other]\t# trailing"));
    assert!(is_toml_table_header("[[arr.of.tables]]"));
    assert!(is_toml_table_header(r#"[tool."dotted.key"]"#));
    assert!(!is_toml_table_header("key = 1"));
    assert!(!is_toml_table_header("# just a comment"));
    assert!(!is_toml_table_header(""));
    assert!(!is_toml_table_header("[unterminated"));
}

#[test]
fn write_pyproject_force_preserves_next_table_with_inline_comment() {
    // Regression: strip_existing_table used to walk past a header that
    // had a trailing `# comment`, eating lines from [tool.other].
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("pyproject.toml");
    fs::write(
        &p,
        "[tool.fermut]\njobs = 2\n\n[tool.other]  # keep me\nkept_key = 1\n",
    )
    .unwrap();
    write_pyproject(&p, "jobs = 8\n", true).unwrap();
    let got = fs::read_to_string(&p).unwrap();
    assert!(got.contains("[tool.other]"));
    assert!(got.contains("kept_key = 1"));
    assert!(!got.contains("jobs = 2"));
}

#[test]
fn count_py_files_walks_recursively() {
    let tmp = tempdir().unwrap();
    fs::create_dir(tmp.path().join("a")).unwrap();
    fs::write(tmp.path().join("a/x.py"), "").unwrap();
    fs::write(tmp.path().join("a/y.py"), "").unwrap();
    fs::write(tmp.path().join("a/z.txt"), "").unwrap();
    assert_eq!(count_py_files(tmp.path()), 2);
}

fn args(path: &Path) -> InitArgs {
    InitArgs {
        path: path.to_path_buf(),
        pyproject: false,
        force: false,
        ci: None,
        with_gha: false,
        with_coverage: false,
        profile: None,
        list_profiles: false,
        dry_run: false,
    }
}

#[test]
fn ci_templates_pin_this_fermut_version() {
    // CI files hold tokens, so they install an exact fermut; a version bump
    // must move these pins too.
    let pin = format!("fermut=={}", env!("CARGO_PKG_VERSION"));
    for ci in [Ci::Github, Ci::Gitlab, Ci::Jenkins] {
        assert!(
            ci.body().contains(&pin),
            "{ci:?} template must contain `{pin}`"
        );
    }
}

#[test]
fn ci_gitlab_and_jenkins_write_side_files_then_refuse_without_force() {
    for (ci, path, body) in [
        (Ci::Gitlab, ".gitlab/fermut.yml", GITLAB_MR_GATE),
        (Ci::Jenkins, "Jenkinsfile.fermut", JENKINS_GATE),
    ] {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
        // The pipeline's own file is never touched.
        fs::write(tmp.path().join(".gitlab-ci.yml"), "own").unwrap();
        fs::write(tmp.path().join("Jenkinsfile"), "own").unwrap();

        let mut dry = args(tmp.path());
        dry.ci = Some(ci);
        dry.dry_run = true;
        run(dry).unwrap();
        assert!(!tmp.path().join(path).exists());

        let mut a = args(tmp.path());
        a.ci = Some(ci);
        run(a).unwrap();
        assert_eq!(fs::read_to_string(tmp.path().join(path)).unwrap(), body);
        assert_eq!(
            fs::read_to_string(tmp.path().join(".gitlab-ci.yml")).unwrap(),
            "own"
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join("Jenkinsfile")).unwrap(),
            "own"
        );

        let mut again = args(tmp.path());
        again.ci = Some(ci);
        assert!(run(again)
            .unwrap_err()
            .to_string()
            .contains("already exists"));
        let mut forced = args(tmp.path());
        forced.ci = Some(ci);
        forced.force = true;
        run(forced).unwrap();
    }
}

#[test]
fn ci_flag_parses_and_conflicts_with_with_gha() {
    use clap::Parser;
    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        init: InitArgs,
    }
    let a = Cli::try_parse_from(["x", "--ci", "gitlab"]).unwrap().init;
    assert_eq!(a.ci, Some(Ci::Gitlab));
    assert!(Cli::try_parse_from(["x", "--ci", "circleci"]).is_err());
    assert!(Cli::try_parse_from(["x", "--ci", "github", "--with-gha"]).is_err());
}

#[test]
fn run_writes_config_and_gha_then_refuses_rerun_without_force() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("pyproject.toml"),
        "[project]\nname = \"x\"\n",
    )
    .unwrap();
    fs::create_dir(tmp.path().join("src")).unwrap();
    let mut a = args(tmp.path());
    a.with_gha = true;
    a.with_coverage = true;
    a.profile = Some("library".into());
    run(a).unwrap();
    let cfg = fs::read_to_string(tmp.path().join("fermut.toml")).unwrap();
    assert!(cfg.contains("# fermut profile: library"));
    assert!(cfg.contains("coverage = \".coverage\""));
    let gha = tmp.path().join(".github/workflows/fermut.yml");
    assert_eq!(fs::read_to_string(&gha).unwrap(), GHA_PR_GATE);

    // GHA alone already exists → refused without --force.
    assert!(write_ci(&gha, GHA_PR_GATE, false).is_err());
    write_ci(&gha, GHA_PR_GATE, true).unwrap();

    let mut again = args(tmp.path());
    again.profile = Some("nightly".into());
    assert!(run(again).is_err());
}

#[test]
fn run_dry_run_writes_nothing() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
    let mut a = args(tmp.path());
    a.dry_run = true;
    a.with_gha = true;
    a.pyproject = true;
    a.profile = Some("pr-gate".into());
    run(a).unwrap();
    assert_eq!(
        fs::read_to_string(tmp.path().join("pyproject.toml")).unwrap(),
        ""
    );
    assert!(!tmp.path().join(".github").exists());
    assert!(!tmp.path().join("fermut.toml").exists());
}

#[test]
fn run_rejects_unknown_profile_and_lists_catalogue() {
    let tmp = tempdir().unwrap();
    let mut a = args(tmp.path());
    a.profile = Some("bogus".into());
    let err = run(a).unwrap_err();
    assert!(err.to_string().contains("unknown profile `bogus`"), "{err}");

    // --list-profiles short-circuits: nothing written.
    let mut a = args(tmp.path());
    a.list_profiles = true;
    run(a).unwrap();
    assert!(!tmp.path().join("fermut.toml").exists());
}

#[test]
fn coverage_status_covers_every_profile_combination() {
    use CoverageDetection::*;
    let cases = [
        (
            Absent,
            false,
            Some(Profile::PrGate),
            "wired (profile pr-gate",
        ),
        (
            Present,
            true,
            Some(Profile::Nightly),
            "off (profile nightly",
        ),
        (Present, true, Some(Profile::Local), "off (profile local"),
        (Present, false, Some(Profile::Library), "honors detected"),
        (
            Absent,
            true,
            Some(Profile::Library),
            "library + --with-coverage",
        ),
        (Absent, false, Some(Profile::Library), "defers to project"),
        (Present, false, None, "coverage detected"),
        (Absent, true, None, "wired (--with-coverage"),
        (Absent, false, None, "off (no coverage"),
    ];
    for (d, w, p, want) in cases {
        let got = coverage_status(d, w, p);
        assert!(got.contains(want), "{d:?}/{w}/{p:?}: {got}");
    }
}

#[test]
fn detect_package_manager_recognizes_each_lockfile() {
    for (file, want) in [
        ("poetry.lock", PackageManager::Poetry),
        ("pdm.lock", PackageManager::Pdm),
        ("Pipfile", PackageManager::Pipenv),
        ("Pipfile.lock", PackageManager::Pipenv),
    ] {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join(file), "").unwrap();
        assert_eq!(detect_package_manager(tmp.path()), want, "{file}");
    }
}

#[test]
fn detect_tests_prefers_tests_then_test() {
    let tmp = tempdir().unwrap();
    assert_eq!(detect_tests(tmp.path()), None);
    fs::create_dir(tmp.path().join("test")).unwrap();
    assert_eq!(detect_tests(tmp.path()), Some(tmp.path().join("test")));
    fs::create_dir(tmp.path().join("tests")).unwrap();
    assert_eq!(detect_tests(tmp.path()), Some(tmp.path().join("tests")));
}

#[test]
fn detect_source_root_skips_non_packages_and_falls_back_to_root() {
    let tmp = tempdir().unwrap();
    fs::create_dir(tmp.path().join("docs")).unwrap();
    fs::write(tmp.path().join("setup.py"), "").unwrap();
    let t = tmp.path().join("test");
    fs::create_dir(&t).unwrap();
    fs::write(t.join("__init__.py"), "").unwrap();
    assert_eq!(detect_source_root(tmp.path()), tmp.path());
}

#[test]
fn find_project_root_without_markers_returns_start() {
    let tmp = tempdir().unwrap();
    let canon = tmp.path().canonicalize().unwrap();
    // No project marker up to /tmp normally; only assert when true.
    if !canon.ancestors().any(crate::util::is_project_root) {
        assert_eq!(find_project_root(tmp.path()), canon);
        // Uncanonicalizable (missing) start is returned as-is.
        let missing = tmp.path().join("nope");
        assert_eq!(find_project_root(&missing), missing);
    }
}

#[test]
fn rel_falls_back_to_full_path_outside_base() {
    assert_eq!(rel(Path::new("/a/b"), Path::new("/c")), "/a/b");
}

#[test]
fn is_toml_table_header_handles_escapes_and_literal_strings() {
    assert!(is_toml_table_header(r#"[a."x\"]y"]"#));
    assert!(is_toml_table_header("[a.'b]c']"));
    assert!(!is_toml_table_header("[a] trailing"));
}

#[test]
fn write_pyproject_creates_missing_file_and_adds_newline() {
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("pyproject.toml");
    write_pyproject(&p, "jobs = 1\n", false).unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "[tool.fermut]\njobs = 1\n");

    let q = tmp.path().join("q.toml");
    fs::write(&q, "[project]").unwrap();
    write_pyproject(&q, "jobs = 1\n", false).unwrap();
    assert_eq!(
        fs::read_to_string(&q).unwrap(),
        "[project]\n\n[tool.fermut]\njobs = 1\n"
    );
}

fn init_args(path: &Path) -> InitArgs {
    InitArgs {
        path: path.to_path_buf(),
        pyproject: false,
        force: false,
        ci: None,
        with_gha: false,
        with_coverage: false,
        profile: None,
        list_profiles: false,
        dry_run: false,
    }
}

#[test]
fn run_list_profiles_writes_nothing() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
    let mut a = init_args(tmp.path());
    a.list_profiles = true;
    run(a).unwrap();
    assert!(!tmp.path().join("fermut.toml").exists());
}

#[test]
fn run_rejects_unknown_profile() {
    let tmp = tempdir().unwrap();
    let mut a = init_args(tmp.path());
    a.profile = Some("bogus".into());
    let err = run(a).unwrap_err().to_string();
    assert!(err.contains("unknown profile `bogus`"));
    assert!(!tmp.path().join("fermut.toml").exists());
}

#[test]
fn run_dry_run_with_gha_writes_nothing() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("pyproject.toml"), "[project]\n").unwrap();
    let mut a = init_args(tmp.path());
    a.dry_run = true;
    a.with_gha = true;
    a.pyproject = true;
    a.profile = Some("nightly".into());
    run(a).unwrap();
    assert_eq!(
        fs::read_to_string(tmp.path().join("pyproject.toml")).unwrap(),
        "[project]\n"
    );
    assert!(!tmp.path().join(".github").exists());
}

#[test]
fn run_writes_config_and_gha_then_refuses_without_force() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
    let mut a = init_args(tmp.path());
    a.with_gha = true;
    a.with_coverage = true;
    a.profile = Some("local".into());
    run(a).unwrap();
    let cfg = fs::read_to_string(tmp.path().join("fermut.toml")).unwrap();
    assert!(cfg.contains("sample = 0.25"));
    assert!(!cfg.contains("coverage = "));
    let gha = tmp.path().join(".github/workflows/fermut.yml");
    assert_eq!(fs::read_to_string(&gha).unwrap(), GHA_PR_GATE);

    let mut a = init_args(tmp.path());
    a.with_gha = true;
    assert!(run(a).unwrap_err().to_string().contains("already exists"));
    // write_ci guards independently of the config writer.
    assert!(write_ci(&gha, GHA_PR_GATE, false).is_err());
    write_ci(&gha, GHA_PR_GATE, true).unwrap();

    // --force overwrites both; no profile + with_coverage wires coverage.
    let mut a = init_args(tmp.path());
    a.with_gha = true;
    a.force = true;
    a.with_coverage = true;
    run(a).unwrap();
    let cfg = fs::read_to_string(tmp.path().join("fermut.toml")).unwrap();
    assert!(cfg.contains("coverage = \".coverage\""));
}

#[test]
fn print_helpers_handle_missing_tests_ty_and_coverage() {
    // Pure stdout helpers: exercise the warning branches; must not panic.
    let mut d = fake_detection();
    d.tests = None;
    d.ty_available = false;
    let opts = InitOpts {
        path: PathBuf::from("/proj"),
        pyproject: false,
        force: false,
        ci: Some(Ci::Gitlab),
        with_coverage: true,
        profile: Some(Profile::PrGate),
        dry_run: true,
    };
    print_detection_summary(&d, &opts, RepoSize::Small);
    print_next_steps(&d, true, None);
    print_next_steps(&d, false, Some(Ci::Jenkins));
}

#[test]
fn coverage_status_covers_every_profile() {
    use CoverageDetection::{Absent, Present};
    let cases = [
        (
            Absent,
            false,
            Some(Profile::PrGate),
            "wired (profile pr-gate",
        ),
        (
            Present,
            false,
            Some(Profile::Nightly),
            "off (profile nightly",
        ),
        (Present, false, Some(Profile::Local), "off (profile local"),
        (Present, false, Some(Profile::Library), "honors detected"),
        (
            Absent,
            true,
            Some(Profile::Library),
            "library + --with-coverage",
        ),
        (Absent, false, Some(Profile::Library), "defers to project"),
        (Present, false, None, "coverage detected"),
        (Absent, true, None, "wired (--with-coverage"),
        (Absent, false, None, "off (no coverage"),
    ];
    for (det, with, prof, want) in cases {
        let got = coverage_status(det, with, prof);
        assert!(got.contains(want), "{got:?} lacks {want:?}");
    }
}

#[test]
fn detect_package_manager_other_lockfiles() {
    for (file, want) in [
        ("poetry.lock", PackageManager::Poetry),
        ("pdm.lock", PackageManager::Pdm),
        ("Pipfile", PackageManager::Pipenv),
    ] {
        let tmp = tempdir().unwrap();
        fs::write(tmp.path().join(file), "").unwrap();
        assert_eq!(detect_package_manager(tmp.path()), want);
    }
}

#[test]
fn detect_source_root_falls_back_to_root() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("loose.py"), "").unwrap();
    fs::create_dir(tmp.path().join("tests")).unwrap();
    fs::write(tmp.path().join("tests/__init__.py"), "").unwrap();
    assert_eq!(detect_source_root(tmp.path()), tmp.path());
}

#[test]
fn pr_gate_ops_keep_every_minimal_dominator() {
    use crate::mutator::Operator;
    for name in PR_GATE_OPS {
        assert!(Operator::from_name(name).is_some(), "unknown op {name}");
    }
    for op in Operator::all().iter().filter(|o| o.is_minimal_only()) {
        assert!(PR_GATE_OPS.contains(&op.name()), "missing {}", op.name());
    }
    // `minimal` keeps these for `<` → `<=` and for `==` / `is` / `in` / chained compares.
    for name in ["boundary-shift", "compare-op-swap"] {
        assert!(PR_GATE_OPS.contains(&name), "missing {name}");
    }
}

#[test]
fn is_toml_table_header_handles_quoted_keys() {
    assert!(is_toml_table_header(r#"[a."b]c"]"#));
    assert!(is_toml_table_header(r#"[a."q\"]"]"#));
    assert!(is_toml_table_header("[a.'b]c']"));
    assert!(is_toml_table_header("[[arr.x]]  # c"));
    assert!(!is_toml_table_header("[a] = 1"));
    assert!(!is_toml_table_header("[unclosed"));
    assert!(!is_toml_table_header("key = 1"));
}

#[test]
fn write_pyproject_adds_newline_to_unterminated_file() {
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("pyproject.toml");
    fs::write(&p, "[project]\nname = \"x\"").unwrap();
    write_pyproject(&p, "jobs = 1\n", false).unwrap();
    assert_eq!(
        fs::read_to_string(&p).unwrap(),
        "[project]\nname = \"x\"\n\n[tool.fermut]\njobs = 1\n"
    );
}
