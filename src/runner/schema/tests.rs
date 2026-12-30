use std::time::Instant;

use super::*;
use crate::runner::pytest::PytestRunner;
use crate::runner::pytest_result::RunResult;
use crate::runner::unittest::UnittestRunner;
use std::os::unix::process::ExitStatusExt;

fn served(code: Option<i32>, error: Option<&str>) -> Served {
    Served {
        // Raw wait status: exit code in the high byte.
        status: code.map(|c| ExitStatus::from_raw(c << 8)),
        result: RunResult::default(),
        wall: Duration::ZERO,
        error: error.map(str::to_string),
        ran: Vec::new(),
        why: HashMap::new(),
        unconfirmed: false,
        unreproduced: false,
        reordered: false,
        stall: None,
    }
}

#[test]
fn verdicts_from_the_schema_stand_except_child_failures_and_unknown_ids() {
    assert!(usable(&served(Some(0), None)));
    assert!(usable(&served(Some(1), None)));
    assert!(
        !usable(&served(None, None)),
        "a timeout before any test began: nothing to confirm it against"
    );
    let mut hung = served(None, None);
    hung.result.unfinished = Some("t.py::loops".into());
    assert!(usable(&hung), "a confirmed hang in a test");
    hung.unconfirmed = true;
    assert!(
        !usable(&hung),
        "a hang the same tests reproduce with no mutant active"
    );
    assert!(
        !usable(&served(Some(3), Some("Traceback ..."))),
        "the child broke itself"
    );
    assert!(
        !usable(&served(Some(3), Some("Traceback ..."))),
        "still unusable once the first failure was warned about"
    );
    assert!(
        !usable(&served(Some(4), None)),
        "ids the template didn't collect"
    );
}

fn unittest_runner() -> UnittestRunner {
    UnittestRunner::new(
        "tests".into(),
        Duration::from_secs(1),
        Duration::from_secs(1),
        IsolationMode::Copy,
        true,
        "python".into(),
        crate::runner::unittest::Discovery::default(),
    )
}

fn some_mutant() -> Arc<Mutant> {
    Arc::new(Mutant {
        id: "src/m.py@1:op:a->b".into(),
        file: "m.py".into(),
        operator: crate::mutator::Operator::ArithOpSwap,
        range: ruff_text_size::TextRange::default(),
        original: "+".into(),
        replacement: "-".into(),
        line: 1,
        stmt_line: 1,
        body_line: 0,
        key: String::new(),
        site: None,
    })
}

#[test]
fn a_unittest_fork_scores_like_python_m_unittest() {
    let (r, m) = (unittest_runner(), some_mutant());
    let label = |s: &Served| r.served_outcome(&m, s, true).status_label();
    assert_eq!(label(&served(Some(0), None)), "survived");
    assert_eq!(label(&served(Some(1), None)), "killed");
    assert_eq!(label(&served(Some(5), None)), "error", "no tests ran");
    let mut sigint = served(None, None);
    sigint.status = Some(ExitStatus::from_raw(libc::SIGINT));
    assert_eq!(label(&sigint), "killed", "died of a KeyboardInterrupt");
    let mut hung = served(None, None);
    hung.result.unfinished = Some("t.T.test_loops".into());
    let o = r.served_outcome(&m, &hung, true);
    assert_eq!(o.hung_in(), Some("t.T.test_loops"));
    assert_eq!(r.natural_selection(&m), None, "no other order to retry");
}

#[test]
fn kills_that_need_confirming_follow_each_runners_exit_codes() {
    let code = |c: i32| ExitStatus::from_raw(c << 8);
    let sigint = ExitStatus::from_raw(libc::SIGINT);
    let (ut, schema) = (unittest_runner(), fake_runner(Path::new("/nonexistent")));
    let py = &schema.inner;
    assert!(ut.killed(code(1)) && ut.killed(sigint));
    assert!(!ut.killed(code(0)) && !ut.killed(code(2)) && !ut.killed(code(5)));
    assert!(py.killed(code(1)) && py.killed(code(2)));
    assert!(!py.killed(code(0)) && !py.killed(code(4)) && !py.killed(sigint));
}

#[test]
fn unsafe_ranges_are_inclusive() {
    let ranges = [(3, 5), (9, 9)];
    assert!(!in_ranges(&ranges, 2));
    assert!(in_ranges(&ranges, 3) && in_ranges(&ranges, 5) && in_ranges(&ranges, 9));
    assert!(!in_ranges(&ranges, 6) && !in_ranges(&ranges, 10));
}

#[test]
fn a_template_that_dies_mid_run_says_how() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(
        tmp.path(),
        r#"echo '{"ready":true}'; read req; echo 'Fatal Python error: boom' >&2; exit 7"#,
    );
    let t = Template::start(&schema).unwrap();
    let e = t
        .request(5, None, false, Duration::from_secs(10))
        .err()
        .unwrap();
    assert!(format!("{e:#}").contains("the template exited"), "{e:#}");
    let why = t.post_mortem();
    assert!(why.contains("exit status: 7"), "{why}");
    assert!(why.contains("Fatal Python error: boom"), "{why}");
}

#[test]
fn some_ids_shows_ten_then_a_count() {
    let ids: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
    assert_eq!(some_ids(&ids[..2]), "t0, t1");
    assert!(
        some_ids(&ids).ends_with("t9 and 2 more"),
        "{}",
        some_ids(&ids)
    );
}

#[test]
fn an_unconfirmed_run_names_the_failing_tests_and_why() {
    let mut s = served(Some(1), None);
    s.ran = vec!["a".into(), "b".into()];
    s.result.failures = vec!["b".into()];
    s.why.insert("b".into(), "MemoryError".into());
    assert_eq!(
        unconfirmed_cause(&Ok(s)),
        "b fail; failures: MemoryError (1)"
    );
    let mut hung = served(None, None);
    hung.result.unfinished = Some("a".into());
    assert_eq!(unconfirmed_cause(&Ok(hung)), "a hangs");
    let broke = served(Some(3), Some("Traceback ...\nRuntimeError: boom\n"));
    assert_eq!(
        unconfirmed_cause(&Ok(broke)),
        "the forked run broke (RuntimeError: boom)"
    );
    assert!(
        unconfirmed_cause(&Err(anyhow::anyhow!("the template exited")))
            .contains("the template exited")
    );
}

#[test]
fn normal_runs_are_counted_by_reason() {
    let counts: HashMap<Normal, u64> = [
        (Normal::Outside, 3),
        (Normal::Unconfirmed, 5),
        (Normal::Unsafe, 0),
    ]
    .into();
    assert_eq!(
        by_reason(&counts),
        "kill or hang not confirmed 5, outside the schema 3"
    );
    assert_eq!(unusable(&served(Some(4), None)), Some(Normal::NotCollected));
    assert_eq!(unusable(&served(None, None)), Some(Normal::HungOutsideTest));
    let mut s = served(Some(1), None);
    s.unconfirmed = true;
    assert_eq!(unusable(&s), Some(Normal::Unconfirmed));
    let mut s = served(Some(1), None);
    s.unreproduced = true;
    assert_eq!(unusable(&s), Some(Normal::NotReproduced));
    assert_eq!(unusable(&served(Some(1), None)), None);
}

#[test]
fn an_unreproduced_kill_names_the_test_and_the_shared_tree() {
    let mut s = served(Some(1), None);
    s.result.failures = vec!["t.py::copies".into()];
    s.why
        .insert("t.py::copies".into(), "shutil.Error: [...]".into());
    let msg = unreproduced_message(&s, &Ok(served(Some(0), None)));
    assert!(
        msg.starts_with("t.py::copies failed with a mutant active"),
        "{msg}"
    );
    assert!(msg.contains("shutil.Error: [...] (1)"), "{msg}");
    assert!(msg.contains("same tests passed;"), "{msg}");
    assert!(msg.contains("share one copy of the project"), "{msg}");
    let mut other = served(Some(1), None);
    other.result.failures = vec!["t.py::lists".into()];
    let msg = unreproduced_message(&s, &Ok(other));
    assert!(
        msg.contains("didn't fail the same way (t.py::lists fail)"),
        "{msg}"
    );
}

#[test]
fn failure_reasons_group_by_first_line() {
    let ids: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
    let why: HashMap<String, String> = [
        ("a", "MemoryError"),
        ("b", "MemoryError"),
        ("c", "AssertionError: nope"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .into();
    assert_eq!(
        failure_reasons(&ids, &why),
        "; failures: MemoryError (2), AssertionError: nope (1)"
    );
    assert_eq!(failure_reasons(&ids, &HashMap::new()), "");
}

#[test]
fn fork_headroom_warns_under_a_gib() {
    const MIB: u64 = 1 << 20;
    let (warn, msg) = fork_headroom(2200 * MIB, 3072 * MIB);
    assert!(warn, "{msg}");
    assert!(
        msg.contains("holds 2200 MiB") && msg.contains("872 MiB left"),
        "{msg}"
    );
    assert!(!fork_headroom(500 * MIB, 3072 * MIB).0);
    assert!(fork_headroom(4000 * MIB, 3072 * MIB)
        .1
        .contains("0 MiB left"));
}

#[test]
fn tail_keeps_the_last_lines() {
    assert_eq!(tail("a\nb\nc", 2), "b\nc");
    assert_eq!(tail("a", 5), "a");
}

/// A schema whose "template" is `sh -c script`, so the protocol and its
/// failure handling run without pytest. Every script gets [`FAKE`]: in its
/// request loop `$id` is the request's id and `reply '<json object>'`
/// answers it.
fn fake_schema(dir: &std::path::Path, script: &str) -> Schema {
    let dir = dir.canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(dir.join("pyproject.toml"), "").unwrap();
    let mirror =
        super::super::build_mirror(&[dir.join("tests")], crate::config::IsolationMode::Copy)
            .unwrap();
    Schema {
        pristine: RwLock::new(Pristine::take(&mirror.root, &mirror.project_root)),
        drifted: AtomicBool::new(false),
        touched: AtomicBool::new(false),
        drift_off: AtomicBool::new(false),
        restores: AtomicU32::new(0),
        empty_pauses: AtomicU32::new(0),
        confirmed: Mutex::new(HashMap::new()),
        serving: RwLock::new(()),
        schematized: HashSet::new(),
        isolation: crate::config::IsolationMode::Copy,
        mirror: Arc::new(mirror),
        index: HashMap::new(),
        serve_args: vec!["-c".into(), format!("{FAKE}{script}").into()],
        python: "/bin/sh".into(),
        rstest: false,
        mem_cap: None,
        private_home: true,
        ready_timeout: Duration::from_secs(10),
        verified: Chunks::new(1),
        template: OnceLock::new(),
        template_starting: AtomicBool::new(false),
        template_dead: AtomicBool::new(false),
        schema_json: dir.join("schema.json"),
        functions: Mutex::new(serde_json::Map::new()),
        unimportable: RwLock::new(Vec::new()),
    }
}

const FAKE: &str = r#"reply() { printf '{"id":%s,%s\n' "$id" "${1#\{}"; }
idof() { id=$(printf %s "$1" | sed -n 's/.*"id":\([0-9]*\).*/\1/p'); }
"#;

#[test]
fn drift_in_the_shared_mirror_is_put_back_and_serving_goes_on() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(tmp.path(), "");
    assert!(!drifted(&schema) && put_back(&schema));
    for _ in 0..MAX_RESTORES {
        let left = schema.mirror.root.join("relative/output/results.csv");
        std::fs::create_dir_all(left.parent().unwrap()).unwrap();
        std::fs::write(&left, "x").unwrap();
        assert!(drifted(&schema));
        assert!(put_back(&schema), "a leftover file is put back");
        assert!(!schema.mirror.root.join("relative").exists());
        assert!(!drifted(&schema));
    }
    // A test that keeps leaving files behind: serving stops for good.
    std::fs::write(schema.mirror.root.join("tests/left.txt"), "x").unwrap();
    assert!(drifted(&schema) && !put_back(&schema));
    assert!(drifted(&schema) && !put_back(&schema));
}

#[test]
fn drift_gone_before_put_back_costs_no_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(tmp.path(), "");
    // Another fork's temp file, seen by `drifted` and deleted since.
    for _ in 0..=MAX_RESTORES {
        schema.drifted.store(true, Ordering::Release);
        assert!(drifted(&schema), "still to be put back");
        assert!(put_back(&schema));
        assert!(!drifted(&schema));
    }
    assert_eq!(schema.restores.load(Ordering::Relaxed), 0);
}

#[test]
fn put_back_answers_at_once_when_nothing_is_waiting() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(tmp.path(), "");
    assert!(put_back(&schema));
    assert_eq!(schema.empty_pauses.load(Ordering::Relaxed), 0, "no pause");
    schema.drift_off.store(true, Ordering::Release);
    assert!(!put_back(&schema), "off for good, even with a clean tree");
}

#[test]
fn drift_that_keeps_vanishing_stops_serving_after_max_empty_pauses() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(tmp.path(), "");
    for _ in 0..MAX_EMPTY_PAUSES {
        schema.drifted.store(true, Ordering::Release);
        assert!(put_back(&schema));
    }
    schema.drifted.store(true, Ordering::Release);
    assert!(!put_back(&schema), "every pause stalls every worker");
    assert!(!put_back(&schema));
}

#[test]
fn put_back_drops_failed_confirmations_drift_may_have_caused() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(tmp.path(), "");
    {
        let mut confirmed = lock_recover(&schema.confirmed);
        confirmed.insert(vec!["t::ok".into()], true);
        confirmed.insert(vec!["t::broke".into()], false);
    }
    std::fs::write(schema.mirror.root.join("tests/left.txt"), "x").unwrap();
    assert!(drifted(&schema) && put_back(&schema));
    let confirmed = lock_recover(&schema.confirmed);
    assert_eq!(confirmed.get(&vec!["t::ok".to_string()]), Some(&true));
    assert!(!confirmed.contains_key(&vec!["t::broke".to_string()]));
}

#[test]
fn drift_in_a_schematized_file_stops_serving_for_good() {
    let tmp = tempfile::tempdir().unwrap();
    let mut schema = fake_schema(tmp.path(), "");
    let rel = PathBuf::from("tests/m.py");
    std::fs::write(schema.mirror.root.join(&rel), "schema").unwrap();
    schema.pristine = RwLock::new(Pristine::take(
        &schema.mirror.root,
        &schema.mirror.project_root,
    ));
    schema.schematized.insert(rel.clone());
    // The project's copy isn't the schema: restoring it would drop it.
    std::fs::remove_file(schema.mirror.root.join(&rel)).unwrap();
    assert!(drifted(&schema) && !put_back(&schema));
    assert!(!schema.mirror.root.join(&rel).exists());
}

#[test]
fn the_template_answers_concurrent_requests_out_of_order() {
    let tmp = tempfile::tempdir().unwrap();
    // Each request answers after `idx` seconds, in its own background job.
    let schema = fake_schema(
        tmp.path(),
        r#"echo '{"ready":true}'
while read req; do
  idof "$req"; reply '{"pid":0}'
  idx=$(printf %s "$req" | sed -n 's/.*"idx":\([0-9]*\).*/\1/p')
  ( sleep "$idx"; reply "{\"status\":$((idx << 8))}" ) &
done"#,
    );
    let t = Template::start(&schema).unwrap();
    let started = Instant::now();
    let (slow, fast) = std::thread::scope(|s| {
        let slow = s.spawn(|| t.request(2, None, false, Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(200));
        let fast = s.spawn(|| t.request(0, None, false, Duration::from_secs(10)));
        (slow.join().unwrap().unwrap(), fast.join().unwrap().unwrap())
    });
    assert_eq!(
        slow.status.and_then(|s| s.code()),
        Some(2),
        "its own answer"
    );
    assert_eq!(
        fast.status.and_then(|s| s.code()),
        Some(0),
        "its own answer"
    );
    assert!(
        fast.wall < Duration::from_secs(1),
        "not queued behind the slow one"
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "ran side by side"
    );
}

fn fake_runner(dir: &std::path::Path) -> SchemaRunner<PytestRunner> {
    SchemaRunner::new(PytestRunner::new(super::super::pytest::PytestConfig {
        tests: vec![dir.join("tests")],
        timeout: Duration::from_secs(30),
        baseline_timeout: Duration::from_secs(30),
        timeout_ceiling: Duration::from_secs(30),
        private_home: true,
        hypothesis_seed: None,
        extra_args: Vec::new(),
        isolation: crate::config::IsolationMode::Copy,
        coverage: None,
        python: Some("/bin/false".into()),
        exe: "pytest",
        smart_order: false,
        kill_order: Arc::new(crate::kill_order::KillOrder::default()),
        kill_sink: Arc::new(Mutex::new(Vec::new())),
        record_kill_sets: false,
        kill_set_sink: Arc::new(Mutex::new(Vec::new())),
        learn_killer: false,
        key_base: dir.to_path_buf(),
        plugin: false,
        baseline_ids: None,
        keep_output: false,
    }))
}

/// A template that answers every request with pid 0 and then `done`,
/// after `delay`.
fn answering(done: &str, delay: &str) -> String {
    format!(
            "echo '{{\"ready\":true,\"unsafe\":[[2,4]]}}'; \
             while read req; do idof \"$req\"; reply '{{\"pid\":0}}'; sleep {delay}; reply '{done}'; done"
        )
}

#[test]
fn template_reports_ready_and_unsafe_ranges_then_serves_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(
        tmp.path(),
        &answering(
            r#"{"status":256,"failed":["t.py::a"],"test_secs":0.5}"#,
            "0",
        ),
    );
    let t = Template::start(&schema).unwrap();
    assert!(t.is_unsafe(3) && !t.is_unsafe(5));
    let s = t.request(5, None, false, Duration::from_secs(10)).unwrap();
    assert_eq!(s.status.and_then(|st| st.code()), Some(1));
    assert_eq!(s.result.failures, ["t.py::a"]);
    assert!((s.result.test_secs - 0.5).abs() < f64::EPSILON);
    assert!(s.error.is_none());
}

#[test]
fn dropping_the_template_lets_it_stop_on_eof_before_killing_it() {
    // Only the template can kill its running children: SIGKILLed with
    // stdin still open, it leaves them spinning in a hanging mutant.
    let tmp = tempfile::tempdir().unwrap();
    let stopped = tmp.path().join("stopped");
    let script = format!(
        "echo '{{\"ready\":true}}'; while read req; do :; done; touch '{}'",
        stopped.display()
    );
    drop(Template::start(&fake_schema(tmp.path(), &script)).unwrap());
    assert!(stopped.exists(), "killed before it saw EOF");
}

#[test]
fn template_that_refuses_or_dies_before_ready_does_not_start() {
    let tmp = tempfile::tempdir().unwrap();
    let refused = fake_schema(tmp.path(), r#"echo '{"ready":false,"error":"no fork"}'"#);
    let e = format!("{:#}", Template::start(&refused).err().unwrap());
    assert!(e.contains("template refused: no fork"), "{e}");

    let tmp = tempfile::tempdir().unwrap();
    let usage = fake_schema(
        tmp.path(),
        r#"echo "ImportError while loading conftest 'tests/conftest.py'." >&2; echo '{"ready":false,"error":"pytest exited 4 before the test loop"}'"#,
    );
    let e = format!("{:#}", Template::start(&usage).err().unwrap());
    assert!(e.contains("pytest exited 4 before the test loop"), "{e}");
    assert!(
        e.contains("ImportError while loading conftest"),
        "a refusal shows pytest's stderr: {e}"
    );

    let tmp = tempfile::tempdir().unwrap();
    let died = fake_schema(tmp.path(), "echo 'ImportError: boom' >&2; exit 1");
    let e = format!("{:#}", Template::start(&died).err().unwrap());
    assert!(e.contains("never became ready"), "{e}");
    assert!(e.contains("ImportError: boom"), "stderr tail is shown: {e}");
    assert!(e.contains("the template exited"), "{e}");
}

#[test]
fn a_refusal_blaming_schematized_files_puts_them_back_and_starts_again() {
    let tmp = tempfile::tempdir().unwrap();
    let mut schema = fake_schema(tmp.path(), "");
    // A reflink, unlike a copy, fails onto an existing file.
    schema.isolation = crate::config::IsolationMode::Reflink;
    let rel = Path::new("tests/tools.py");
    std::fs::write(schema.mirror.project_root.join(rel), "original\n").unwrap();
    let file = schema.mirror.root.join(rel);
    std::fs::write(&file, "schematized\n").unwrap();
    let real = file.canonicalize().unwrap();
    lock_recover(&schema.functions).insert(
        real.display().to_string(),
        serde_json::json!([[1, 5, 7], [9, 9, 10]]),
    );
    // Refuses while the file is schematized, blaming it; serves once not.
    schema.serve_args = vec![
        "-c".into(),
        format!(
            r#"{FAKE}if grep -q schematized '{f}'; then
  echo '{{"ready":false,"error":"1 errors during collection","files":["{f}"]}}'
else
  echo '{{"ready":true}}'; while read req; do :; done
fi"#,
            f = real.display()
        )
        .into(),
    ];
    let log = crate::util::logged(|| assert!(start_putting_back(&schema).is_ok()));
    assert!(
        log.contains("running 5 mutant(s) of tests/tools.py normally"),
        "{log}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "original\n");
    assert_eq!(
        *schema.unimportable.read().unwrap(),
        [(5, 7), (9, 10)],
        "its mutants spawn"
    );
    let json = std::fs::read_to_string(&schema.schema_json).unwrap();
    assert!(
        !json.contains("tools.py"),
        "the template no longer switches it: {json}"
    );
    assert!(!drifted(&schema), "the put-back file is the new pristine");
}

#[test]
fn a_refusal_blaming_nothing_new_does_not_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(
        tmp.path(),
        r#"echo '{"ready":false,"error":"e","files":["/not/in/the/mirror.py"]}'"#,
    );
    let e = format!("{:#}", start_putting_back(&schema).err().unwrap());
    assert!(e.contains("template refused: e"), "{e}");
    assert!(schema.unimportable.read().unwrap().is_empty());

    // A mirror file the schema never switched has nothing to put back.
    let tmp = tempfile::tempdir().unwrap();
    let mut schema = fake_schema(tmp.path(), "");
    let file = schema.mirror.root.join("tests/plain.py");
    std::fs::write(&file, "plain\n").unwrap();
    schema.serve_args = vec![
        "-c".into(),
        format!(
            r#"echo '{{"ready":false,"error":"e","files":["{}"]}}'"#,
            file.canonicalize().unwrap().display()
        )
        .into(),
    ];
    let e = format!("{:#}", start_putting_back(&schema).err().unwrap());
    assert!(e.contains("template refused: e"), "{e}");
    assert!(schema.unimportable.read().unwrap().is_empty());
}

#[test]
fn a_put_back_whose_original_is_gone_fails_the_start() {
    let tmp = tempfile::tempdir().unwrap();
    let mut schema = fake_schema(tmp.path(), "");
    // Schematized in the mirror, but missing from the project.
    let file = schema.mirror.root.join("tests/gone.py");
    std::fs::write(&file, "schematized\n").unwrap();
    let real = file.canonicalize().unwrap();
    lock_recover(&schema.functions)
        .insert(real.display().to_string(), serde_json::json!([[1, 5, 7]]));
    schema.serve_args = vec![
        "-c".into(),
        format!(
            r#"echo '{{"ready":false,"error":"e","files":["{}"]}}'"#,
            real.display()
        )
        .into(),
    ];
    let e = format!("{:#}", start_putting_back(&schema).err().unwrap());
    assert!(
        e.contains("template refused: e"),
        "the refusal is the context: {e}"
    );
    assert!(schema.unimportable.read().unwrap().is_empty());
}

#[test]
fn a_mutant_of_a_put_back_file_runs_normally() {
    let tmp = tempfile::tempdir().unwrap();
    let (runner, m) = serving(tmp.path(), r#"{"status":0}"#);
    runner
        .schema
        .get()
        .unwrap()
        .as_ref()
        .unwrap()
        .unimportable
        .write()
        .unwrap()
        .push((5, 5));
    let _ = runner.run(&m);
    assert_eq!(runner.spawned.load(Ordering::Relaxed), 1);
    assert_eq!(
        lock_recover(&runner.normal).get(&Normal::Unimportable),
        Some(&1)
    );
}

#[test]
fn a_run_the_template_timed_out_has_no_status() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(
        tmp.path(),
        &answering(r#"{"status":9,"timed_out":true}"#, "0"),
    );
    let t = Template::start(&schema).unwrap();
    let s = t.request(1, None, false, Duration::from_secs(10)).unwrap();
    assert!(s.status.is_none(), "timed out");
}

#[test]
fn requests_carry_the_timeout_and_ids_map_into_and_out_of_the_mirror() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let log = dir.join("req.json");
    let schema = fake_schema(
        &dir,
        &format!(
            r#"echo '{{"ready":true}}'; read req; echo "$req" > '{}'; idof "$req"; reply '{{"pid":0}}'; \
                   reply "{{\"status\":256,\"failed\":[\"tests/t.py::t[$(pwd -P)/x]\"]}}""#,
            log.display()
        ),
    );
    let t = Template::start(&schema).unwrap();
    let root = schema.mirror.root.display().to_string();
    let id = format!("tests/t.py::t[{}/x]", dir.display());
    let s = t
        .request(
            7,
            Some(std::slice::from_ref(&id)),
            false,
            Duration::from_millis(1500),
        )
        .unwrap();
    let req: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&log).unwrap()).unwrap();
    assert_eq!(req["timeout"], 1.5);
    assert_eq!(req["ids"][0], format!("tests/t.py::t[{root}/x]"));
    assert_eq!(s.result.failures, [id], "mapped back to the project");
}

#[test]
fn a_template_that_exits_mid_request_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(
        tmp.path(),
        r#"echo '{"ready":true}'; read req; idof "$req"; reply '{"pid":0}'; exit 0"#,
    );
    let t = Template::start(&schema).unwrap();
    assert!(t.request(1, None, false, Duration::from_secs(10)).is_err());
}

#[test]
fn chunks_hand_out_each_slice_once_and_open_when_all_pass() {
    let c = Chunks::new(3);
    assert_eq!((c.claim(), c.claim()), (Some(0), Some(1)));
    c.finish(true);
    c.finish(true);
    assert!(!c.passed(), "slice 2 not checked yet");
    assert_eq!(c.claim(), Some(2));
    assert_eq!(c.claim(), None, "every slice handed out");
    c.finish(true);
    assert!(c.passed());

    let bad = Chunks::new(2);
    let _ = (bad.claim(), bad.claim());
    bad.finish(false);
    bad.finish(true);
    assert!(bad.failed());
    assert!(!bad.passed(), "one failed slice keeps the schema off");
}

#[test]
fn verify_resumes_a_slice_past_a_test_whose_fork_crashed() {
    let check = |resumed: &str| {
        let tmp = tempfile::tempdir().unwrap();
        // Crashes (SIGSEGV) on t.py::net unless asked to resume after it.
        let script = format!(
            r#"echo '{{"ready":true}}'
while read req; do
  idof "$req"; reply '{{"pid":0}}'
  case "$req" in
    *after*) reply '{resumed}' ;;
    *) reply '{{"status":11,"unfinished":"t.py::net"}}' ;;
  esac
done"#
        );
        let schema = fake_schema(tmp.path(), &script);
        verify(
            &Template::start(&schema).unwrap(),
            (0, 1),
            Duration::from_secs(10),
        )
    };
    // Each returns at all only because the slice resumed past t.py::net.
    assert!(check(r#"{"status":0}"#), "crash skipped, rest passed");
    assert!(
        check(r#"{"status":256,"failed":["t.py::a"]}"#),
        "a failure is left to kill confirmation"
    );
    assert!(
        check(r#"{"status":11,"unfinished":"t.py::net"}"#),
        "the same test crashing again ends the slice instead of looping"
    );
    assert!(
        !check(r#"{"status":768,"error":"Traceback"}"#),
        "a broken helper still fails it"
    );
}

#[test]
fn the_survivor_audit_picks_the_first_and_a_stable_five_percent() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    let picks = |runner: &SchemaRunner<PytestRunner>| -> Vec<bool> {
        (0..4000)
            .map(|i| runner.audit_pick(&format!("src/m.py@{i}:op:a->b")))
            .collect()
    };
    let (a, b) = (fake_runner(&dir), fake_runner(&dir));
    let (pa, pb) = (picks(&a), picks(&b));
    assert!(pa[0], "the first survivor is always audited");
    assert_eq!(pa[1..], pb[1..], "the same mutants every run");
    let n = pa[1..].iter().filter(|&&p| p).count();
    assert!((140..=260).contains(&n), "~5% of 3999: {n}");
}

#[test]
fn a_tiny_schema_skips_the_template() {
    assert!(!worth_a_template(0, 14));
    assert!(!worth_a_template(27, 14), "under 2 per worker");
    assert!(worth_a_template(28, 14));
    assert!(worth_a_template(2, 1));
}

#[test]
fn a_crashed_child_is_not_a_verdict() {
    let served = |raw: i32| Served {
        status: Some(ExitStatus::from_raw(raw)),
        result: RunResult::default(),
        wall: Duration::ZERO,
        error: None,
        ran: Vec::new(),
        why: HashMap::new(),
        unconfirmed: false,
        unreproduced: false,
        reordered: false,
        stall: None,
    };
    assert!(!usable(&served(libc::SIGSEGV)));
    assert!(!usable(&served(libc::SIGABRT)));
    assert!(usable(&served(1 << 8)), "exit 1: a real kill");
    assert!(usable(&served(0)));
}

#[test]
fn a_kill_counts_only_if_its_tests_pass_with_no_mutant_active() {
    for (no_mutant, kill_stands) in [
        (r#"{"status":0}"#, true),
        (r#"{"status":256,"failed":["t.py::a"]}"#, false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().canonicalize().unwrap().join("requests");
        let script = format!(
                "echo '{{\"ready\":true}}'\n\
                 while read req; do echo \"$req\" >> '{}'; idof \"$req\"; reply '{{\"pid\":0}}'; reply '{no_mutant}'; done",
                log.display()
            );
        let schema = fake_schema(tmp.path(), &script);
        let runner = fake_runner(&tmp.path().canonicalize().unwrap());
        let t = Template::start(&schema).unwrap();
        let ran = vec!["t.py::a".to_string(), "t.py::b".to_string()];
        assert_eq!(runner.confirm(&schema, &t, &ran), kill_stands);
        assert_eq!(runner.confirm(&schema, &t, &ran), kill_stands, "cached");
        let requests = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            requests.lines().count(),
            1,
            "one fork per test list: {requests}"
        );
        assert!(
            requests.contains(r#""idx":0"#) && requests.contains(r#"["t.py::a","t.py::b"]"#),
            "the same tests, no mutant active: {requests}"
        );
    }
}

/// A schemata runner serving one mutant (index 5) from a fake template
/// that hangs it in `t.py::loops` and answers a no-mutant run with
/// `no_mutant`. The spawn path can't run anything (`python = /bin/false`).
fn hanging(dir: &std::path::Path, no_mutant: &str) -> (SchemaRunner<PytestRunner>, Arc<Mutant>) {
    let script = format!(
        r#"echo '{{"ready":true}}'
while read req; do
  idof "$req"; reply '{{"pid":0}}'
  case "$req" in
    *'"idx":5'*) sleep 1; reply '{{"status":9,"timed_out":true,"unfinished":"t.py::loops","ran":["t.py::a","t.py::loops"]}}' ;;
    *) reply '{no_mutant}' ;;
  esac
done"#
    );
    let mut schema = fake_schema(dir, &script);
    let mutant = some_mutant();
    schema.index.insert(mutant.id.clone(), 5);
    let mut runner = fake_runner(&dir.canonicalize().unwrap());
    runner.limits_mut().unwrap().timeout = Duration::from_millis(200);
    assert!(runner.schema.set(Some(schema)).is_ok());
    // Not the always-audited first one; this id is outside the 5% sample.
    runner.first_audited.store(true, Ordering::Relaxed);
    assert!(!runner.audit_pick(&mutant.id));
    (runner, mutant)
}

/// A fake template that extends mutant 5's run and times it out at the
/// extended deadline in a test that began `ago` seconds before.
fn extended(dir: &std::path::Path, ago: u32) -> (SchemaRunner<PytestRunner>, Arc<Mutant>) {
    let log = dir.canonicalize().unwrap().join("requests");
    let script = format!(
        r#"echo '{{"ready":true}}'
while read req; do
  idof "$req"; reply '{{"pid":0}}'
  case "$req" in
    *'"idx":5'*)
      echo "$req" >> '{log}'
      reply "{{\"status\":9,\"timed_out\":true,\"extended\":2.0,\"unfinished\":\"t.py::b\",\"unfinished_since\":$(python3 -c 'import time; print(time.time() - {ago})'),\"ran\":[\"t.py::a\",\"t.py::b\"]}}" ;;
    *) reply '{{"status":0}}' ;;
  esac
done"#,
        log = log.display()
    );
    let mut schema = fake_schema(dir, &script);
    let mutant = some_mutant();
    schema.index.insert(mutant.id.clone(), 5);
    let mut runner = fake_runner(&dir.canonicalize().unwrap());
    runner.limits_mut().unwrap().timeout = Duration::from_secs(1);
    assert!(runner.schema.set(Some(schema)).is_ok());
    runner.first_audited.store(true, Ordering::Relaxed);
    (runner, mutant)
}

#[test]
fn a_run_still_slow_when_extended_is_an_error_without_a_second_run() {
    let tmp = tempfile::tempdir().unwrap();
    let (runner, mutant) = extended(tmp.path(), 0);
    let o = runner.run(&mutant).unwrap();
    assert!(
        matches!(&o, MutantOutcome::Error { message, .. } if message.contains("too slow to decide")),
        "{o:?}"
    );
    let requests = std::fs::read_to_string(tmp.path().join("requests")).unwrap();
    assert_eq!(requests.lines().count(), 1, "{requests}");
    let req: serde_json::Value = serde_json::from_str(requests.trim()).unwrap();
    assert_eq!(req["timeout"].as_f64(), Some(1.0));
    assert_eq!(req["ceiling"].as_f64(), Some(30.0), "{req}");
    assert_eq!(runner.spawned.load(Ordering::Relaxed), 0);
}

#[test]
fn an_extended_run_that_then_hangs_is_timed_out() {
    let tmp = tempfile::tempdir().unwrap();
    let (runner, mutant) = extended(tmp.path(), 100);
    let o = runner.run(&mutant).unwrap();
    assert!(
        matches!(&o, MutantOutcome::TimedOut { hung_in: Some(t), .. } if t == "t.py::b"),
        "{o:?}"
    );
}

#[test]
fn a_hang_the_no_mutant_run_clears_is_a_timeout_without_a_second_run() {
    let tmp = tempfile::tempdir().unwrap();
    let (runner, mutant) = hanging(tmp.path(), r#"{"status":0}"#);
    let o = runner.run(&mutant).unwrap();
    assert!(
        matches!(&o, MutantOutcome::TimedOut { hung_in: Some(t), .. } if t == "t.py::loops"),
        "{o:?}"
    );
    assert_eq!(runner.spawned.load(Ordering::Relaxed), 0, "no spawn re-run");
    assert_eq!(runner.hangs.load(Ordering::Relaxed), 1);
}

#[test]
fn a_hang_the_no_mutant_run_reproduces_goes_to_the_spawn_path() {
    let tmp = tempfile::tempdir().unwrap();
    let (runner, mutant) = hanging(tmp.path(), r#"{"status":256,"failed":["t.py::loops"]}"#);
    let _ = runner.run(&mutant);
    assert_eq!(runner.spawned.load(Ordering::Relaxed), 1);
    assert_eq!(runner.hangs.load(Ordering::Relaxed), 0);
}

/// Smart ordering's kill that the same order reproduces with no mutant
/// active is retried in coverage order: a pass there is the verdict
/// (no spawn, no audit); a second unconfirmed kill goes to spawn.
#[test]
fn an_order_broken_kill_is_retried_in_coverage_order() {
    for (retry, survived) in [
        (r#"{"status":0}"#, true),
        (
            r#"{"status":256,"failed":["tests/t.py::wide"],"ran":["tests/t.py::wide"]}"#,
            false,
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let log = dir.join("requests");
        // First mutant run kills; the no-mutant run reproduces it; the
        // second mutant run answers `retry`.
        let script = format!(
            r#"echo '{{"ready":true}}'
while read req; do
  echo "$req" >> '{log}'
  idof "$req"; reply '{{"pid":0}}'
  case "$req" in
    *'"idx":5'*) if [ -e '{log}.k' ]; then reply '{retry}'; else touch '{log}.k'; reply '{{"status":256,"failed":["tests/t.py::narrow"],"ran":["tests/t.py::narrow"]}}'; fi ;;
    *) reply '{{"status":256,"failed":["tests/t.py::narrow"]}}' ;;
  esac
done"#,
            log = log.display()
        );
        let mut schema = fake_schema(&dir, &script);
        std::fs::write(dir.join("foo.py"), "a = 1\nb = 2\n").unwrap();
        std::fs::write(
            dir.join("coverage.json"),
            r#"{"files":{"foo.py":{"contexts":{
                    "1":["tests/t.py::wide|run"],
                    "2":["tests/t.py::wide|run","tests/t.py::narrow|run"]}}}}"#,
        )
        .unwrap();
        let ctx =
            crate::coverage::CoverageContexts::from_json(&dir.join("coverage.json"), &dir, &dir)
                .unwrap();
        let mutant = Arc::new(Mutant {
            file: dir.join("foo.py"),
            line: 2,
            stmt_line: 2,
            body_line: 0,
            key: String::new(),
            ..(*some_mutant()).clone()
        });
        let natural = ctx.tests_for_mutant(&mutant).unwrap().to_vec();
        schema.index.insert(mutant.id.clone(), 5);
        let mut runner = fake_runner(&dir);
        runner.inner.coverage = Some(ctx);
        runner.inner.smart_order = true;
        assert!(runner.schema.set(Some(schema)).is_ok());

        let o = runner.run(&mutant);
        assert_eq!(runner.audited.load(Ordering::Relaxed), 0);
        let requests = std::fs::read_to_string(&log).unwrap();
        let retried = requests
            .lines()
            .filter(|r| r.contains(r#""idx":5"#))
            .nth(1)
            .unwrap_or_default();
        assert!(
            retried.contains(&serde_json::to_string(&natural).unwrap()),
            "retried in coverage order: {requests}"
        );
        if survived {
            assert_eq!(o.unwrap().status_label(), "survived");
            assert_eq!(
                runner.spawned.load(Ordering::Relaxed),
                0,
                "no spawn, no audit"
            );
        } else {
            assert_eq!(runner.spawned.load(Ordering::Relaxed), 1, "spawn judges it");
        }
    }
}

#[test]
fn verify_fails_only_when_the_helper_itself_breaks() {
    let check = |done: &str, delay: &str, timeout: Duration| {
        let tmp = tempfile::tempdir().unwrap();
        let schema = fake_schema(tmp.path(), &answering(done, delay));
        verify(&Template::start(&schema).unwrap(), (0, 1), timeout)
    };
    let secs = Duration::from_secs(10);
    assert!(check(r#"{"status":0}"#, "0", secs));
    // Failing and hung tests are left to each kill's confirmation.
    assert!(check(r#"{"status":256,"failed":["t.py::a"]}"#, "0", secs));
    assert!(check(r#"{"status":9,"timed_out":true}"#, "0", secs));
    assert!(!check(r#"{"status":768,"error":"Traceback"}"#, "0", secs));
    assert!(!check(r#"{"not":"a result"}"#, "0", secs));
}

#[test]
fn a_template_that_fails_to_start_is_not_retried() {
    let tmp = tempfile::tempdir().unwrap();
    let starts = tmp.path().canonicalize().unwrap().join("starts");
    let schema = fake_schema(
        tmp.path(),
        &format!("echo x >> '{}'; exit 1", starts.display()),
    );
    for _ in 0..2 {
        assert_eq!(with_template(&schema, |_| Ok(Some(1))), None);
    }
    assert_eq!(std::fs::read_to_string(&starts).unwrap(), "x\n");
}

#[test]
fn a_template_whose_request_fails_is_dropped_for_the_run() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(tmp.path(), &answering(r#"{"status":0}"#, "0"));
    assert_eq!(with_template(&schema, |_| Ok(Some(1))), Some(1));
    assert_eq!(
        with_template(&schema, |_| -> Result<Option<i32>> { bail!("wedged") }),
        None
    );
    let mut called = false;
    let out = with_template(&schema, |_| {
        called = true;
        Ok(Some(1))
    });
    assert_eq!(out, None);
    assert!(!called, "a dead template is not asked again");
}

#[test]
fn a_schema_that_fails_to_build_leaves_every_mutant_to_the_spawn_path() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(dir.join("pyproject.toml"), "").unwrap();
    let runner = fake_runner(&dir);
    runner.prepare(&[]).unwrap();
    assert!(runner.schema().is_none());
}

#[test]
fn each_runner_tells_the_schema_how_to_serve_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(dir.join("pyproject.toml"), "").unwrap();
    let mirror = super::super::build_mirror(&[dir.join("tests")], IsolationMode::Copy).unwrap();
    let json = Path::new("schema.json");
    let m = some_mutant();

    let mut runner = fake_runner(&dir);
    let py = &mut runner.inner;
    py.hypothesis_seed = Some(7);
    py.extra_args = vec!["-k".into(), "x".into()];
    let os = |v: &[&std::ffi::OsStr]| v.iter().map(|s| s.to_os_string()).collect::<Vec<_>>();
    assert_eq!(
        py.serve_args(&mirror, json),
        os(&[
            "serve".as_ref(),
            mirror.root.as_os_str(),
            json.as_os_str(),
            "--tb=no".as_ref(),
            "-q".as_ref(),
            "--hypothesis-seed=7".as_ref(),
            "-k".as_ref(),
            "x".as_ref(),
            mirror.tests[0].as_os_str(),
        ])
    );
    assert_eq!(SchemaInner::timeout(py), Duration::from_secs(30));
    assert_eq!(
        py.selection(&m, Some("t.py::k")),
        Some(vec!["t.py::k".into()])
    );
    assert!(!py.schema_env().rstest);
    py.exe = "rstest";
    assert!(py.schema_env().rstest, "rstest's vendored pytest");
    assert!(!py.record_all());
    py.record_kill_sets = true;
    assert!(py.record_all(), "a kill set needs every failing test");

    let ut = unittest_runner();
    assert_eq!(
        ut.serve_args(&mirror, json),
        os(&[
            "serve-unittest".as_ref(),
            mirror.root.as_os_str(),
            json.as_os_str(),
            mirror.tests[0].as_os_str(),
            ut.pattern.as_ref(),
            "".as_ref(),
            mirror.root.as_os_str(),
        ])
    );
    assert_eq!(SchemaInner::timeout(&ut), Duration::from_secs(1));
    assert_eq!(ut.selection(&m, None), None, "the whole suite");
    assert_eq!(ut.selection(&m, Some("t.T.k")), Some(vec!["t.T.k".into()]));
    assert!(!ut.record_all());
}

#[test]
fn a_served_kill_records_its_kill_set_only_when_asked_and_recording() {
    let tmp = tempfile::tempdir().unwrap();
    let mut runner = fake_runner(&tmp.path().canonicalize().unwrap());
    let py = &mut runner.inner;
    let m = some_mutant();
    let mut kill = served(Some(1), None);
    kill.result.failures = vec!["t.py::a".into()];
    for (record_kill_sets, record, recorded) in
        [(false, true, 0), (true, false, 0), (true, true, 1)]
    {
        py.record_kill_sets = record_kill_sets;
        let o = py.served_outcome(&m, &kill, record);
        assert_eq!(o.status_label(), "killed");
        assert_eq!(
            py.take_kill_sets().len(),
            recorded,
            "record_kill_sets={record_kill_sets} record={record}"
        );
    }
}

/// A schemata runner serving one mutant (index 5) from a fake template
/// that answers it with `done` and a no-mutant run with a pass.
fn serving(dir: &std::path::Path, done: &str) -> (SchemaRunner<PytestRunner>, Arc<Mutant>) {
    let script = format!(
        r#"echo '{{"ready":true}}'
while read req; do
  idof "$req"; reply '{{"pid":0}}'
  case "$req" in
    *'"idx":5'*) reply '{done}' ;;
    *) reply '{{"status":0}}' ;;
  esac
done"#
    );
    let mut schema = fake_schema(dir, &script);
    let mutant = some_mutant();
    schema.index.insert(mutant.id.clone(), 5);
    let runner = fake_runner(&dir.canonicalize().unwrap());
    assert!(runner.schema.set(Some(schema)).is_ok());
    (runner, mutant)
}

/// Once a file came and went in the shared tree, a kill the no-mutant run
/// clears must happen again with the mutant still active; one that doesn't
/// (a test broken by another fork's file, #349) goes to the spawn path. In a
/// tree nothing touched, the kill stands without a re-run.
#[test]
fn a_kill_that_does_not_reproduce_goes_to_the_spawn_path() {
    // (tree touched, re-run reply, spawned, tests marked flaky)
    for (touched, again, spawned, flaky) in [
        (
            true,
            r#"{"status":256,"failed":["t.py::a"],"ran":["t.py::a"]}"#,
            0,
            false,
        ),
        (true, r#"{"status":0,"ran":["t.py::a"]}"#, 1, true),
        (false, r#"{"status":0,"ran":["t.py::a"]}"#, 0, false),
        (
            true,
            r#"{"status":256,"failed":["t.py::b"],"ran":["t.py::b"]}"#,
            1,
            true,
        ),
        // The re-run itself broke: no evidence the test flakes.
        (
            true,
            r#"{"status":256,"error":"boom","ran":["t.py::a"]}"#,
            1,
            false,
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let seen = dir.join("seen");
        // The mirror's root, when the template is to touch it.
        let root = dir.join("root");
        let script = format!(
            r#"echo '{{"ready":true}}'
while read req; do
  if [ -e '{root}' ]; then f="$(cat '{root}')/scratch"; touch "$f"; rm "$f"; fi
  idof "$req"; reply '{{"pid":0}}'
  case "$req" in
    *'"idx":5'*) if [ -e '{seen}' ]; then reply '{again}'; else touch '{seen}'; reply '{{"status":256,"failed":["t.py::a"],"ran":["t.py::a"]}}'; fi ;;
    *) reply '{{"status":0}}' ;;
  esac
done"#,
            seen = seen.display(),
            root = root.display()
        );
        let mut schema = fake_schema(&dir, &script);
        if touched {
            std::fs::write(&root, schema.mirror.root.to_str().unwrap()).unwrap();
        }
        let mutant = some_mutant();
        schema.index.insert(mutant.id.clone(), 5);
        let runner = fake_runner(&dir);
        assert!(runner.schema.set(Some(schema)).is_ok());
        runner.first_audited.store(true, Ordering::Relaxed);

        let o = runner.run(&mutant);
        assert_eq!(
            runner.spawned.load(Ordering::Relaxed),
            spawned,
            "touched={touched} again={again}"
        );
        if spawned == 0 {
            assert_eq!(o.unwrap().status_label(), "killed");
        } else {
            assert_eq!(
                lock_recover(&runner.normal).get(&Normal::NotReproduced),
                Some(&1)
            );
        }
        let want: &[&str] = if flaky { &["t.py::a"] } else { &[] };
        assert_eq!(runner.take_flakes(), want, "again={again}");
    }
}

#[test]
fn an_audit_stands_on_a_usable_fork_and_falls_back_otherwise() {
    let tmp = tempfile::tempdir().unwrap();
    let (runner, m) = serving(
        tmp.path(),
        r#"{"status":256,"failed":["t.py::a"],"ran":["t.py::a"]}"#,
    );
    let o = runner.audit(&m, "t.py::a").unwrap();
    assert_eq!(o.map(|o| o.status_label()), Some("killed"));

    // A broken child: the spawn path answers, and it can't run here.
    let tmp = tempfile::tempdir().unwrap();
    let (runner, m) = serving(tmp.path(), r#"{"status":768,"error":"Traceback"}"#);
    assert!(
        !matches!(runner.audit(&m, "t.py::a"), Ok(Some(_))),
        "not scored from the fork"
    );
}

/// [`SchemaRunner::probe`] on [`serving`]'s mutant: its answer, and
/// whether it fell back to `spawn` (which says "killed").
fn probe(done: &str, audit_first: bool) -> (bool, bool) {
    let tmp = tempfile::tempdir().unwrap();
    let (runner, m) = serving(tmp.path(), done);
    runner.first_audited.store(!audit_first, Ordering::Relaxed);
    let spawned = std::cell::Cell::new(false);
    let ids = ["t.py::a".to_string()];
    let killed = runner
        .probe(&m.id, &ids, || {
            spawned.set(true);
            Ok(true)
        })
        .unwrap();
    (killed, spawned.get())
}

#[test]
fn a_probe_answers_from_the_fork_or_falls_back_to_spawn() {
    let kill = r#"{"status":256,"failed":["t.py::a"],"ran":["t.py::a"]}"#;
    assert_eq!(probe(kill, false), (true, false), "a confirmed kill");
    assert_eq!(probe(r#"{"status":0}"#, false), (false, false), "survived");
    assert_eq!(
        probe(r#"{"status":0}"#, true),
        (true, true),
        "an audited survivor: the normal run stands"
    );
    let tmp = tempfile::tempdir().unwrap();
    let (runner, m) = serving(tmp.path(), r#"{"status":0}"#);
    runner.first_audited.store(false, Ordering::Relaxed);
    let ids = ["t.py::a".to_string()];
    assert!(!runner.probe(&m.id, &ids, || Ok(false)).unwrap());
    assert_eq!(runner.disagreed.load(Ordering::Relaxed), 0, "spawn agreed");
    for done in [
        r#"{"status":1024}"#,
        r#"{"status":1280}"#,
        r#"{"status":768,"error":"Traceback"}"#,
        r#"{"status":11}"#,
    ] {
        assert_eq!(probe(done, false), (true, true), "{done}: spawn decides");
    }
    let hung = r#"{"status":9,"timed_out":true,"unfinished":"t.py::a","ran":["t.py::a"]}"#;
    assert_eq!(probe(hung, false), (false, false), "a timeout is no kill");
}

#[test]
fn a_probe_of_an_entry_outside_the_schema_spawns() {
    let tmp = tempfile::tempdir().unwrap();
    let (runner, _) = serving(tmp.path(), r#"{"status":0}"#);
    assert!(runner.probe("hom:x+y", &[], || Ok(true)).unwrap());
    assert_eq!(runner.spawned.load(Ordering::Relaxed), 1);
}

#[test]
fn a_probe_kill_the_no_mutant_run_reproduces_spawns() {
    // Every request, the no-mutant one included, fails t.py::a.
    let tmp = tempfile::tempdir().unwrap();
    let m = some_mutant();
    let mut schema = fake_schema(
        tmp.path(),
        &answering(
            r#"{"status":256,"failed":["t.py::a"],"ran":["t.py::a"]}"#,
            "0",
        ),
    );
    schema.index.insert(m.id.clone(), 5);
    let runner = fake_runner(&tmp.path().canonicalize().unwrap());
    assert!(runner.schema.set(Some(schema)).is_ok());
    let ids = ["t.py::a".to_string()];
    assert!(
        !runner.probe(&m.id, &ids, || Ok(false)).unwrap(),
        "spawn's answer"
    );
    assert_eq!(runner.spawned.load(Ordering::Relaxed), 1);
}

#[test]
fn a_probe_in_a_function_that_ran_before_the_fork_spawns() {
    // `answering` reports indices 2..=4 unsafe; this entry is 3.
    let tmp = tempfile::tempdir().unwrap();
    let m = some_mutant();
    let mut schema = fake_schema(tmp.path(), &answering(r#"{"status":0}"#, "0"));
    schema.index.insert(m.id.clone(), 3);
    let runner = fake_runner(&tmp.path().canonicalize().unwrap());
    assert!(runner.schema.set(Some(schema)).is_ok());
    let ids = ["t.py::a".to_string()];
    assert!(
        runner.probe(&m.id, &ids, || Ok(true)).unwrap(),
        "spawn's answer"
    );
    assert_eq!(runner.spawned.load(Ordering::Relaxed), 1);
    assert_eq!(runner.served.load(Ordering::Relaxed), 0);
}

#[test]
fn a_single_edit_entry_keeps_the_first_order_shape() {
    let mut m = (*some_mutant()).clone();
    m.range = ruff_text_size::TextRange::new(3.into(), 4.into());
    let entry = SchemaEntry::from(&m);
    assert_eq!(
        entry.to_json(Path::new("m.py")),
        serde_json::json!({"id": m.id, "file": "m.py", "start": 3, "end": 4, "replacement": "-"})
    );
    let hom = SchemaEntry {
        edits: vec![(3, 4, "-".into()), (9, 10, "0".into())],
        ..entry
    };
    assert_eq!(
        hom.to_json(Path::new("m.py"))["edits"][1],
        serde_json::json!({"start": 9, "end": 10, "replacement": "0"})
    );
}

#[test]
fn helper_failure_carries_its_exit_status_and_stderr() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "cat >/dev/null; echo 'bad input' >&2; exit 3"]);
    let e = format!("{:#}", run_with_stdin(cmd, b"[]").err().unwrap());
    assert!(
        e.contains("exit status: 3") && e.contains("bad input"),
        "{e}"
    );

    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "cat"]);
    assert_eq!(run_with_stdin(cmd, b"echo").unwrap(), b"echo");
}

#[test]
fn every_normal_reason_has_its_own_label() {
    let all = [
        Normal::NoSchema,
        Normal::Outside,
        Normal::Checking,
        Normal::CheckFailed,
        Normal::TreeChanged,
        Normal::NoTemplate,
        Normal::Unsafe,
        Normal::Unimportable,
        Normal::Unconfirmed,
        Normal::NotReproduced,
        Normal::ChildBroke,
        Normal::Crashed,
        Normal::NotCollected,
        Normal::HungOutsideTest,
        Normal::OtherExit,
    ];
    let labels: HashSet<_> = all.iter().map(|r| r.label()).collect();
    assert_eq!(labels.len(), all.len(), "{labels:?}");
}

#[test]
fn an_unconfirmed_run_with_no_failures_says_how_it_ended() {
    assert_eq!(
        unconfirmed_cause(&Ok(served(Some(2), None))),
        "the run exited exit status: 2"
    );
    assert_eq!(
        unconfirmed_cause(&Ok(served(None, None))),
        "the run timed out before any test"
    );
}

#[test]
fn mutants_outside_the_mirrored_project_stay_out_of_the_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(tmp.path(), "");
    let entry = |file: PathBuf| SchemaEntry {
        id: "m".into(),
        file,
        edits: vec![(0, 1, "x".into())],
    };
    let inside = schema.mirror.project_root.join("tests/m.py");
    // Not `tmp/../elsewhere`: `target_for` strips the prefix lexically first.
    let outside = tmp.path().parent().unwrap().join("elsewhere/m.py");
    let (input, schematized) = schema_input(&schema.mirror, &[entry(inside), entry(outside)]);
    assert_eq!(input.len(), 1);
    assert_eq!(input[0]["file"], "tests/m.py");
    assert_eq!(schematized, HashSet::from([PathBuf::from("tests/m.py")]));
}

#[test]
fn a_template_with_daemon_threads_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let schema = fake_schema(
        tmp.path(),
        r#"echo '{"ready":true,"threads":["pool (lib.py:3)"]}'; read req"#,
    );
    let log = crate::util::logged(|| assert!(Template::start(&schema).is_ok()));
    assert!(log.contains("daemon thread(s): pool (lib.py:3)"), "{log}");
}

#[test]
fn a_runner_that_served_everything_logs_no_reasons() {
    let tmp = tempfile::tempdir().unwrap();
    let mut runner = fake_runner(tmp.path());
    *runner.served.get_mut() = 2;
    let log = crate::util::logged(|| drop(runner));
    assert!(log.contains("0 run normally\n"), "{log}");
}

#[test]
fn only_an_unconfirmed_verdict_of_a_full_run_is_retried_in_coverage_order() {
    let kill = r#"{"status":256,"failed":["tests/t.py::wide"],"ran":["tests/t.py::wide"]}"#;
    let hang = r#"{"status":9,"timed_out":true,"unfinished":"tests/t.py::wide","ran":["tests/t.py::wide"]}"#;
    let pass = r#"{"status":0}"#;
    // (the mutant's run, the no-mutant run, narrowed to one test, mutant runs)
    for (mutant_run, no_mutant, only, runs) in [
        (kill, kill, None, 2),
        (kill, kill, Some("tests/t.py::wide"), 1),
        (hang, kill, None, 1),
        (pass, pass, None, 1),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let log = dir.join("requests");
        let script = format!(
            r#"echo '{{"ready":true}}'
while read req; do
  echo "$req" >> '{log}'
  idof "$req"; reply '{{"pid":0}}'
  case "$req" in
    *'"idx":5'*) reply '{mutant_run}' ;;
    *) reply '{no_mutant}' ;;
  esac
done"#,
            log = log.display()
        );
        let mut schema = fake_schema(&dir, &script);
        std::fs::write(dir.join("foo.py"), "a = 1\n").unwrap();
        std::fs::write(
            dir.join("coverage.json"),
            r#"{"files":{"foo.py":{"contexts":{"1":["tests/t.py::wide|run"]}}}}"#,
        )
        .unwrap();
        let ctx =
            crate::coverage::CoverageContexts::from_json(&dir.join("coverage.json"), &dir, &dir)
                .unwrap();
        let mutant = Arc::new(Mutant {
            file: dir.join("foo.py"),
            ..(*some_mutant()).clone()
        });
        schema.index.insert(mutant.id.clone(), 5);
        let mut runner = fake_runner(&dir);
        runner.inner.coverage = Some(ctx);
        runner.inner.smart_order = true;
        assert!(runner.schema.set(Some(schema)).is_ok());

        let _ = runner.serve(&mutant, only, false);
        let requests = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            requests
                .lines()
                .filter(|r| r.contains(r#""idx":5"#))
                .count(),
            runs,
            "{mutant_run} {only:?}: {requests}"
        );
    }
}

#[test]
fn a_mutant_is_served_only_after_the_suite_check_passed() {
    let tmp = tempfile::tempdir().unwrap();
    let (runner, m) = serving(tmp.path(), r#"{"status":0}"#);
    assert!(runner.serve(&m, None, false).is_ok());
    let schema = runner.schema.get().unwrap().as_ref().unwrap();
    assert!(schema.verified.passed());
}

#[test]
fn the_first_survivor_is_audited_and_a_kill_never() {
    let kill = r#"{"status":256,"failed":["t.py::a"],"ran":["t.py::a"]}"#;
    let hang = r#"{"status":9,"timed_out":true,"unfinished":"t.py::a","ran":["t.py::a"]}"#;
    for (done, audited) in [(r#"{"status":0}"#, 1), (hang, 1), (kill, 0)] {
        let tmp = tempfile::tempdir().unwrap();
        let (runner, m) = serving(tmp.path(), done);
        let _ = runner.run(&m);
        assert_eq!(runner.audited.load(Ordering::Relaxed), audited, "{done}");
    }
}

#[test]
fn a_normal_run_disagrees_only_across_the_detected_line() {
    let m = some_mutant();
    let r = unittest_runner();
    let outcome = |code| r.served_outcome(&m, &served(code, None), false);
    let (survived, killed, error) = (outcome(Some(0)), outcome(Some(1)), outcome(Some(5)));
    let timed_out = outcome(None);
    assert_eq!(timed_out.status_label(), "timeout");
    assert!(!disagrees(false, &survived) && disagrees(true, &survived));
    assert!(disagrees(false, &killed) && !disagrees(true, &killed));
    assert!(disagrees(false, &timed_out) && !disagrees(true, &timed_out));
    assert!(!disagrees(false, &error) && !disagrees(true, &error));
}

#[test]
fn the_end_of_run_summary_reports_the_audit_when_there_was_one() {
    let dir = Path::new("/nonexistent");
    let log = crate::util::logged(|| {
        let r = fake_runner(dir);
        r.served.store(3, Ordering::Relaxed);
        r.audited.store(2, Ordering::Relaxed);
        r.disagreed.store(1, Ordering::Relaxed);
    });
    assert!(log.contains("3 mutants run from the schema"), "{log}");
    assert!(
        log.contains("audit re-ran 2 survivor(s)/timeout(s) the normal way; 1 agreed, 1 didn't"),
        "{log}"
    );
    assert_eq!(crate::util::logged(|| drop(fake_runner(dir))), "");
}

#[test]
fn verify_reports_failing_and_lost_tests_apart() {
    let report = |first: &str, resumed: &str| {
        let tmp = tempfile::tempdir().unwrap();
        let script = format!(
            r#"echo '{{"ready":true}}'
while read req; do
  idof "$req"; reply '{{"pid":0}}'
  case "$req" in
    *after*) reply '{resumed}' ;;
    *) reply '{first}' ;;
  esac
done"#
        );
        let schema = fake_schema(tmp.path(), &script);
        let t = Template::start(&schema).unwrap();
        crate::util::logged(|| assert!(verify(&t, (0, 1), Duration::from_secs(10))))
    };
    let pass = r#"{"status":0}"#;
    // The crashed test is also listed as failed: counted once, as lost.
    let crash = r#"{"status":11,"unfinished":"t.py::net","failed":["t.py::net"]}"#;
    let fail = r#"{"status":256,"failed":["t.py::a"]}"#;
    for (first, resumed, want) in [
        (crash, fail, "1 test(s) fail and 1 crash"),
        (crash, pass, "0 test(s) fail and 1 crash"),
        (fail, pass, "1 test(s) fail and 0 crash"),
    ] {
        let log = report(first, resumed);
        assert!(log.contains(want), "{want}: {log}");
    }
    assert!(!report(pass, pass).contains("with no mutant active"));
}

#[test]
fn a_template_that_keeps_refusing_is_restarted_three_times() {
    let tmp = tempfile::tempdir().unwrap();
    let mut schema = fake_schema(tmp.path(), "");
    let starts = tmp.path().canonicalize().unwrap().join("starts");
    let mut files = Vec::new();
    for n in 1..=6 {
        let rel = format!("tests/f{n}.py");
        std::fs::write(schema.mirror.project_root.join(&rel), "").unwrap();
        let at = schema.mirror.root.join(&rel);
        std::fs::write(&at, "").unwrap();
        files.push(at.canonicalize().unwrap());
        lock_recover(&schema.functions).insert(
            files[n - 1].display().to_string(),
            serde_json::json!([[1, n, n]]),
        );
    }
    // Start `n` blames `f<n>.py`: always one it hasn't blamed before.
    schema.serve_args = vec![
        "-c".into(),
        format!(
            r#"echo x >> '{s}'; n=$(grep -c x '{s}')
echo '{{"ready":false,"error":"e","files":["{dir}/f'$n'.py"]}}'"#,
            s = starts.display(),
            dir = files[0].parent().unwrap().display()
        )
        .into(),
    ];
    assert!(start_putting_back(&schema).is_err());
    let n = std::fs::read_to_string(&starts).unwrap().lines().count();
    assert_eq!(n, 1 + MAX_UNSCHEMATIZE as usize);
}

/// The real helper on a real file: which mutants make it into the schema, and
/// when the schema is kept.
#[test]
fn the_schema_is_built_from_the_prepared_mutants() {
    let python = which::which("python3").expect("python3 on PATH");
    let build = |entries: bool, ops: &[&str]| {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(dir.join("pyproject.toml"), "").unwrap();
        let src = "K = 1 + 2 - 3\ndef f(a, b):\n    return a * b / a\n";
        std::fs::write(dir.join("m.py"), src).unwrap();
        let mutants: Vec<Arc<Mutant>> = crate::mutator::visitor::collect(&dir.join("m.py"), src)
            .unwrap()
            .into_iter()
            .filter(|m| m.operator == crate::mutator::Operator::ArithOpSwap)
            .filter(|m| ops.contains(&m.original.as_str()))
            .map(Arc::new)
            .collect();
        assert_eq!(mutants.len(), ops.len());
        let mut runner = fake_runner(&dir);
        runner.inner.python = Some(python.clone());
        if entries {
            runner.prepare_entries(mutants.iter().map(|m| m.as_ref().into()).collect());
        } else {
            runner.prepare(&mutants).unwrap();
        }
        // One worker: a schema is worth a template from two mutants on.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        pool.install(|| {
            let mut size = None;
            let log = crate::util::logged(|| size = runner.schema().map(|s| s.index.len()));
            (size, log)
        })
    };
    let (size, log) = build(false, &["+", "-", "*", "/"]);
    assert_eq!(size, Some(2), "{log}");
    assert!(
        log.contains("2 mutants in the schema, 2 outside it"),
        "{log}"
    );
    assert_eq!(build(true, &["*", "/"]).0, Some(2));
    let (size, log) = build(false, &["*"]);
    assert_eq!(size, None, "one mutant isn't worth a template");
    assert!(log.contains("not worth"), "{log}");
}

#[test]
fn the_schema_runner_passes_through_what_only_the_inner_runner_knows() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(dir.join("pyproject.toml"), "").unwrap();
    std::fs::write(dir.join("m.py"), "a + b\n").unwrap();
    let runner = fake_runner(&dir);
    lock_recover(&runner.inner.kill_sink).push(crate::kill_order::KillRecord {
        file: "m.py".into(),
        operator: "op".into(),
        nodeid: "t.py::a".into(),
    });
    lock_recover(&runner.inner.kill_set_sink).push(crate::runner::kill_sets::KillSetRecord {
        mutant_id: "m".into(),
        file: "m.py".into(),
        operator: "op".into(),
        line: 1,
        status: "killed",
        kill_set: Vec::new(),
    });
    assert_eq!(runner.take_kill_records()[0].nodeid, "t.py::a");
    assert_eq!(runner.take_kill_sets()[0].status, "killed");

    assert_eq!(runner.baseline_deselection(), None);
    let some = crate::runner::Deselection {
        deselected: ["t.py::slow".to_string()].into(),
        ran: Default::default(),
    };
    *lock_recover(&runner.inner.deselection) = Some(some.clone());
    assert_eq!(runner.baseline_deselection(), Some(some));

    let m = Arc::new(Mutant {
        file: dir.join("m.py"),
        range: ruff_text_size::TextRange::new(2.into(), 3.into()),
        ..(*some_mutant()).clone()
    });
    let ran = runner.run_tests(&m, &["t.py::a".into()]);
    assert!(!matches!(ran, Ok(None)), "the inner runner answers");

    let unittest = unittest_runner();
    assert_eq!(unittest.timeout_ceiling(), Duration::from_secs(1));
}
