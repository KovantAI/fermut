//! Schemata mode for the pytest runner (on by default on Unix; `--no-schemata`),
//! and opt-in for rstest and unittest (`--schemata`).
//!
//! Instead of splicing one mutant into a mirror and starting pytest per
//! mutant, every function-body mutant is compiled into one *schema* up front:
//! each mutated function gets a switch on an active-mutant index (see
//! `python/pytest_fermut/_fermut_schema.py`). One *template* — a pytest
//! process that imported and collected the suite once — serves every rayon
//! worker: a worker runs a mutant by asking it to fork a child with that index
//! active, and the template runs those children side by side. The
//! child runs the same selected tests a spawned pytest would, in the same
//! order, and the verdict goes through the same classification as the spawn
//! path.
//!
//! Anything the schema can't serve safely runs on the wrapped runner
//! ([`SchemaInner`]) exactly as without `--schemata`: mutants outside function
//! bodies, ones that would warn at compile time, functions that already ran
//! inside the template (their results may have been stored before the fork),
//! a template that failed to start or died, a child that broke itself, and
//! a run that timed out.
//! The baseline is always the cold, spawn-path run.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use tracing::{debug, info, warn};

use super::pristine::Pristine;
use super::pytest::{run_timing, PytestRunner};
use super::pytest_result::RunResult;
use super::python::pytest_interpreter;
use super::unittest::UnittestRunner;
use super::{configure_mirror_cmd, precompile, BaselineStatus, Mirror, Runner};
use crate::config::IsolationMode;
use crate::mutator::Mutant;
use crate::report::{MutantOutcome, Timing};
use crate::sync::lock_recover;

/// The helper script, written next to the schema mirror.
const SCRIPT_SOURCE: &str = include_str!("../../python/pytest_fermut/_fermut_schema.py");

/// Waiting for a template's `{"pid"}` after a request: a fork is instant, so
/// missing this means the template is wedged.
const FORK_TIMEOUT: Duration = Duration::from_secs(30);

/// Waiting for the result past the run's timeout: the template enforces the
/// timeout itself and only has to kill and reap the child. Missing this means
/// the template is wedged.
const REAP_GRACE: Duration = Duration::from_secs(5);

/// At drop, how long the template gets after stdin's EOF to kill and reap its
/// running children before it is killed itself.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// What the schema needs from the runner it wraps: how to start its template,
/// what a mutant's fork runs, and how a served run becomes a verdict.
pub(crate) trait SchemaInner: Runner {
    fn schema_env(&self) -> SchemaEnv;
    /// The per-mutant timeout, read per request: set after the baseline.
    fn timeout(&self) -> Duration;
    /// The most a slow run may take in all (see [`super::stall`]); no
    /// extension when it is [`Self::timeout`].
    fn timeout_ceiling(&self) -> Duration {
        self.timeout()
    }
    /// The helper's arguments after its script path: the command, the
    /// mirror root, `schema_json`, then the runner's own.
    fn serve_args(&self, mirror: &Mirror, schema_json: &Path) -> Vec<OsString>;
    /// The tests a fork runs for `mutant`, in order (`None`: all of them),
    /// as the spawn path would select them; `only` narrows to one.
    fn selection(&self, mutant: &Arc<Mutant>, only: Option<&str>) -> Option<Vec<String>>;
    /// Whether a run that ended with `status` killed the mutant. A kill must
    /// be confirmed with no mutant active before it stands.
    fn killed(&self, status: ExitStatus) -> bool;
    /// The outcome the spawn path would have given for `served`.
    fn served_outcome(&self, mutant: &Arc<Mutant>, served: &Served, record: bool) -> MutantOutcome;
    /// Run every selected test even past a failure.
    fn record_all(&self) -> bool {
        false
    }
    /// The tests for `mutant` in the order coverage recorded them, close to
    /// the suite's own order: no learned or breadth reordering. `None` when
    /// the selection has no other order to try.
    fn natural_selection(&self, _mutant: &Arc<Mutant>) -> Option<Vec<String>> {
        None
    }
}

/// How the template runs, fixed when the schema is built.
pub(crate) struct SchemaEnv {
    tests: PathBuf,
    isolation: IsolationMode,
    python: PathBuf,
    private_home: bool,
    mem_cap: Option<u64>,
    baseline_timeout: Duration,
    /// The template runs on rstest's vendored pytest.
    rstest: bool,
}

impl SchemaInner for PytestRunner {
    fn schema_env(&self) -> SchemaEnv {
        SchemaEnv {
            tests: self.tests.clone(),
            isolation: self.isolation,
            python: pytest_interpreter(self.python.as_deref()),
            private_home: self.private_home,
            mem_cap: self.mem_cap,
            baseline_timeout: self.baseline_timeout,
            rstest: self.exe == "rstest",
        }
    }

    fn timeout(&self) -> Duration {
        self.timeout
    }

    fn timeout_ceiling(&self) -> Duration {
        self.timeout_ceiling
    }

    fn serve_args(&self, mirror: &Mirror, schema_json: &Path) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "serve".into(),
            mirror.root.clone().into(),
            schema_json.into(),
            "--tb=no".into(),
            "-q".into(),
        ];
        if let Some(seed) = self.hypothesis_seed {
            args.push(format!("--hypothesis-seed={seed}").into());
        }
        args.extend(self.extra_args.iter().map(Into::into));
        args.push(mirror.tests.clone().into());
        args
    }

    fn selection(&self, mutant: &Arc<Mutant>, only: Option<&str>) -> Option<Vec<String>> {
        let (key_file, key_op) = self.kill_key(mutant);
        self.coverage_ids(mutant, only.as_ref().map(std::slice::from_ref))
            .map(|ids| {
                if self.smart_order {
                    self.kill_order.order(&ids, &key_file, key_op)
                } else {
                    ids
                }
            })
    }

    fn natural_selection(&self, mutant: &Arc<Mutant>) -> Option<Vec<String>> {
        let ctx = self.coverage.as_ref().filter(|_| self.smart_order)?;
        ctx.tests_for_mutant(mutant).map(<[String]>::to_vec)
    }

    /// A failing test (1) or one interrupting the run (2).
    fn killed(&self, status: ExitStatus) -> bool {
        matches!(status.code(), Some(1 | 2))
    }

    fn served_outcome(&self, mutant: &Arc<Mutant>, served: &Served, record: bool) -> MutantOutcome {
        let (key_file, key_op) = self.kill_key(mutant);
        let waited = (served.status, None);
        if record && self.record_kill_sets {
            self.record_kill_set(
                mutant,
                &waited,
                Some(&served.result),
                false,
                &key_file,
                key_op,
            );
        }
        self.classify_run(
            mutant,
            waited,
            Some(&served.result),
            false,
            None,
            &key_file,
            key_op,
        )
        .with_timing(run_timing(served.wall, Some(&served.result)))
    }

    fn record_all(&self) -> bool {
        self.record_kill_sets
    }
}

/// unittest never narrows per mutant: each fork runs the whole suite,
/// failfast, as `python -m unittest discover -f` does.
impl SchemaInner for UnittestRunner {
    fn schema_env(&self) -> SchemaEnv {
        SchemaEnv {
            tests: self.tests.clone(),
            isolation: self.isolation,
            python: self.python.clone(),
            private_home: self.private_home,
            mem_cap: self.mem_cap,
            baseline_timeout: self.baseline_timeout,
            rstest: false,
        }
    }

    fn timeout(&self) -> Duration {
        self.timeout
    }

    fn serve_args(&self, mirror: &Mirror, schema_json: &Path) -> Vec<OsString> {
        // The baseline already ran `discover_command`, which fails on a
        // directory outside the project, so the mapping holds here.
        let (top, cwd) = self
            .mirror_dirs(mirror)
            .unwrap_or_else(|_| (None, mirror.root.clone()));
        vec![
            "serve-unittest".into(),
            mirror.root.clone().into(),
            schema_json.into(),
            mirror.tests.clone().into(),
            self.pattern.clone().into(),
            top.unwrap_or_default().into(),
            cwd.into(),
        ]
    }

    fn selection(&self, _mutant: &Arc<Mutant>, only: Option<&str>) -> Option<Vec<String>> {
        only.map(|k| vec![k.to_string()])
    }

    /// A failing test (1), or a KeyboardInterrupt the interpreter died of.
    fn killed(&self, status: ExitStatus) -> bool {
        status.code() == Some(1) || status.signal() == Some(libc::SIGINT)
    }

    fn served_outcome(&self, mutant: &Arc<Mutant>, served: &Served, _: bool) -> MutantOutcome {
        let outcome = match served.status {
            None => MutantOutcome::timed_out_in(mutant.clone(), served.result.unfinished.clone()),
            Some(status) => super::unittest::verdict(mutant, status.code()),
        };
        outcome.with_timing(Timing {
            duration_ms: u64::try_from(served.wall.as_millis()).unwrap_or(u64::MAX),
            test_ms: None,
        })
    }
}

/// One schema case: a mutant's edits (a higher-order mutant has several).
pub(crate) struct SchemaEntry {
    pub(crate) id: String,
    pub(crate) file: PathBuf,
    /// `(start, end, replacement)` byte edits in `file`.
    pub(crate) edits: Vec<(u32, u32, String)>,
}

impl From<&Mutant> for SchemaEntry {
    fn from(m: &Mutant) -> Self {
        Self {
            id: m.id.clone(),
            file: m.file.clone(),
            edits: vec![(
                u32::from(m.range.start()),
                u32::from(m.range.end()),
                m.replacement.clone(),
            )],
        }
    }
}

impl SchemaEntry {
    /// The helper's input: a single edit keeps the first-order shape.
    fn to_json(&self, rel: &Path) -> serde_json::Value {
        match self.edits.as_slice() {
            [(start, end, replacement)] => serde_json::json!({
                "id": self.id, "file": rel,
                "start": start, "end": end, "replacement": replacement,
            }),
            edits => serde_json::json!({
                "id": self.id, "file": rel,
                "edits": edits.iter().map(|(start, end, replacement)| serde_json::json!({
                    "start": start, "end": end, "replacement": replacement,
                })).collect::<Vec<_>>(),
            }),
        }
    }
}

pub struct SchemaRunner<R> {
    inner: R,
    /// Mutants handed over by [`Runner::prepare`]; the schema is built from
    /// them on the first `run`, so a fully cached run never pays for it.
    mutants: Mutex<Vec<SchemaEntry>>,
    schema: OnceLock<Option<Schema>>,
    /// Set by the worker that builds the schema; the others run their
    /// mutants normally meanwhile instead of waiting on it.
    building: AtomicBool,
    /// Mutants run from the schema vs on the spawn path, for the end-of-run
    /// summary.
    served: AtomicU64,
    spawned: AtomicU64,
    /// Of `spawned`, how many per [`Normal`] reason.
    normal: Mutex<HashMap<Normal, u64>>,
    /// Of `served`, the timeouts: hangs the no-mutant confirmation pinned on
    /// the mutant, which no longer pay their timeout again on the spawn path.
    hangs: AtomicU64,
    /// Audit (see [`AUDIT_RATE`]): how many survivors and timeouts were re-run
    /// the normal way, and how many of those the normal run disagreed with.
    audited: AtomicU64,
    disagreed: AtomicU64,
    first_audited: AtomicBool,
}

/// Why a mutant ran the normal way instead of from the schema, counted for
/// the end-of-run summary.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Normal {
    /// No schema: still building, not worth a template, or it failed to build.
    NoSchema,
    /// The schema couldn't hold the mutant (module level, class body, …).
    Outside,
    /// This worker was checking the suite with no mutant active.
    Checking,
    /// The suite failed that check: no more serving.
    CheckFailed,
    /// The shared mirror changed and couldn't be put back.
    TreeChanged,
    /// No template: starting, failed to start, or stopped answering.
    NoTemplate,
    /// Its function already ran in the template, before the fork.
    Unsafe,
    /// Its file broke the template's import, so it was put back unschematized.
    Unimportable,
    /// Its kill or hang also happens with no mutant active (or the tree changed).
    Unconfirmed,
    /// Its kill didn't happen again when the same tests re-ran with it active.
    NotReproduced,
    /// The forked child broke itself (exit 3 with a traceback).
    ChildBroke,
    /// The forked child died of a crash signal.
    Crashed,
    /// A test id the template didn't collect (exit 4).
    NotCollected,
    /// Timed out before any test began.
    HungOutsideTest,
    /// An exit code the schema doesn't score (`probe`).
    OtherExit,
}

impl Normal {
    fn label(self) -> &'static str {
        match self {
            Self::NoSchema => "no schema",
            Self::Outside => "outside the schema",
            Self::Checking => "while checking the suite",
            Self::CheckFailed => "suite check failed",
            Self::TreeChanged => "tree changed",
            Self::NoTemplate => "no template",
            Self::Unsafe => "ran in the template",
            Self::Unimportable => "file broke the template's import",
            Self::Unconfirmed => "kill or hang not confirmed",
            Self::NotReproduced => "kill didn't reproduce",
            Self::ChildBroke => "fork broke",
            Self::Crashed => "fork crashed",
            Self::NotCollected => "test id not collected",
            Self::HungOutsideTest => "hung outside a test",
            Self::OtherExit => "other exit code",
        }
    }
}

/// "a 3, b 1": counts by reason, most first.
fn by_reason(counts: &HashMap<Normal, u64>) -> String {
    let mut counts: Vec<_> = counts.iter().filter(|(_, n)| **n > 0).collect();
    counts.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.label().cmp(b.0.label())));
    counts
        .iter()
        .map(|(r, n)| format!("{} {n}", r.label()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Fraction of survivors and timeouts from the schema re-run the normal way.
/// Confirmation catches a fork-only failure or hang in tests that also fail
/// or hang with no mutant active; this samples for what it can't see —
/// something in a fork making a test pass that a fresh process fails, or
/// hanging only on a path the mutant takes. Picked by mutant id, so the same
/// ones every run, plus the first so even a small run checks one.
const AUDIT_RATE: f64 = 0.05;
const AUDIT_SEED: u64 = 0x5c4e_a0d1;

/// Tells the template to run on rstest's vendored pytest
/// (`_fermut_schema.py`'s `RSTEST_ENV`).
const RSTEST_ENV: &str = "FERMUT_RSTEST";

/// The built schema: one read-only mirror shared by every template.
struct Schema {
    /// Shared with the template, which maps node ids into and out of it.
    mirror: Arc<Mirror>,
    /// Mutant id → its index in the schema. Absent ids run on the spawn path.
    index: HashMap<String, u64>,
    /// Template command line after the interpreter: script, `serve`, args.
    serve_args: Vec<std::ffi::OsString>,
    python: PathBuf,
    /// The runner is rstest: the template runs on rstest's vendored pytest.
    rstest: bool,
    /// Per-mutant memory cap each forked child sets on itself.
    mem_cap: Option<u64>,
    /// The template runs with a private `HOME` and gives each fork its own.
    private_home: bool,
    /// How long a template may take to import and collect the suite; also
    /// bounds the verification run.
    ready_timeout: Duration,
    /// Whether the suite passes on the schema with no mutant active (see
    /// [`verify`]), checked one slice per worker.
    verified: Chunks,
    /// The one template every worker forks from; started by the first worker
    /// to need it (see [`with_template`]).
    template: OnceLock<Option<Template>>,
    template_starting: AtomicBool,
    template_dead: AtomicBool,
    /// The mirror as built, and whether a run has left it changed since.
    /// Forks share it, so a test that fails midway through moving a file
    /// leaves it moved for every later fork: [`put_back`] restores it once no
    /// fork is running, or, when it can't, mutants run normally from then on,
    /// in per-worker mirrors that are put back after each run.
    pristine: RwLock<Pristine>,
    /// Drift seen and not yet put back.
    drifted: AtomicBool,
    /// Drift that can't be put back: no more serving.
    drift_off: AtomicBool,
    restores: AtomicU32,
    /// [`put_back`]s that found the drift gone (see [`MAX_EMPTY_PAUSES`]).
    empty_pauses: AtomicU32,
    /// [`SchemaRunner::confirm`]'s verdict per test list.
    confirmed: Mutex<HashMap<Vec<String>, bool>>,
    /// Held to read by every request in flight, to write by [`put_back`].
    serving: RwLock<()>,
    /// Mirror-relative files the schema rewrote: the project's copy isn't
    /// what the build left, so drift there can't be put back.
    schematized: HashSet<PathBuf>,
    isolation: IsolationMode,
    /// What the template reads: `{"functions": {realpath: [[first, lo, hi]]}}`.
    schema_json: PathBuf,
    functions: Mutex<serde_json::Map<String, serde_json::Value>>,
    /// Index ranges of files [`unschematize`] put back: their mutants spawn.
    unimportable: RwLock<Vec<(u64, u64)>>,
}

/// How many times a refusing template is restarted with the files it blamed
/// put back (see [`unschematize`]) before every mutant runs normally.
const MAX_UNSCHEMATIZE: u32 = 3;

/// How many times one run puts the shared mirror back before it gives up on
/// serving: a test that keeps leaving files behind would otherwise stall
/// every worker on each of its kills.
const MAX_RESTORES: u32 = 3;

/// How many times [`put_back`] may pause every worker to find the drift gone
/// (another fork's temp file, deleted by the time it looked) before it gives
/// up on serving: such pauses put nothing back, so [`MAX_RESTORES`] never
/// counts them, and tests that keep writing scratch files into the tree would
/// otherwise stall every worker on most kills for the whole run.
const MAX_EMPTY_PAUSES: u32 = 10;

#[derive(Deserialize)]
struct SchematizeOutput {
    mutants: HashMap<String, SchematizeEntry>,
    functions: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct SchematizeEntry {
    idx: Option<u64>,
    fallback: Option<String>,
}

impl<R: SchemaInner> SchemaRunner<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            mutants: Mutex::new(Vec::new()),
            schema: OnceLock::new(),
            normal: Mutex::new(HashMap::new()),
            building: AtomicBool::new(false),
            served: AtomicU64::new(0),
            spawned: AtomicU64::new(0),
            hangs: AtomicU64::new(0),
            audited: AtomicU64::new(0),
            disagreed: AtomicU64::new(0),
            first_audited: AtomicBool::new(false),
        }
    }

    /// The schema, built by the first worker to ask. `None` while another
    /// worker is still building it (run this mutant normally) or if it
    /// couldn't be built.
    fn schema(&self) -> Option<&Schema> {
        if let Some(schema) = self.schema.get() {
            return schema.as_ref();
        }
        if self.building.swap(true, Ordering::AcqRel) {
            return None;
        }
        let mutants = std::mem::take(&mut *lock_recover(&self.mutants));
        let workers = rayon::current_num_threads();
        let built = match self.build_schema(&mutants) {
            Ok(schema) if !worth_a_template(schema.index.len(), workers) => {
                info!(
                    "schemata: {} mutant(s) in the schema for {workers} workers — not worth \
                     a template; running them normally",
                    schema.index.len()
                );
                None
            }
            Ok(schema) => Some(schema),
            Err(e) => {
                warn!(
                    "--schemata: couldn't build the schema, running every mutant normally: {e:#}"
                );
                None
            }
        };
        let _ = self.schema.set(built);
        self.schema.get().and_then(Option::as_ref)
    }

    /// Hand over schema entries directly (higher-order mutants, `fermut hom`).
    pub(crate) fn prepare_entries(&self, entries: Vec<SchemaEntry>) {
        *lock_recover(&self.mutants) = entries;
    }

    fn build_schema(&self, mutants: &[SchemaEntry]) -> Result<Schema> {
        let env = self.inner.schema_env();
        let mirror = Mirror::build(&env.tests, env.isolation)?;
        let script = mirror.plugin_dir.join("_fermut_schema.py");
        std::fs::write(&script, SCRIPT_SOURCE)
            .with_context(|| format!("writing {}", script.display()))?;
        let (input, schematized) = schema_input(&mirror, mutants);
        let python = env.python;
        let mut cmd = Command::new(&python);
        cmd.arg(&script).arg("schematize").arg(&mirror.root);
        configure_mirror_cmd(&mut cmd, &mirror, env.private_home)?;
        let out = run_with_stdin(cmd, &serde_json::to_vec(&input)?)?;
        let parsed: SchematizeOutput =
            serde_json::from_slice(&out).context("parsing the schematize output")?;
        // After the rewrite: every Python subprocess a test spawns then skips
        // recompiling the (much larger) schema source.
        precompile(&mirror.root, &python);

        let mut index = HashMap::new();
        let mut fallbacks: HashMap<String, usize> = HashMap::new();
        for (id, entry) in parsed.mutants {
            match (entry.idx, entry.fallback) {
                (Some(idx), _) => {
                    index.insert(id, idx);
                }
                (None, why) => *fallbacks.entry(why.unwrap_or_default()).or_default() += 1,
            }
        }
        let mut reasons: Vec<_> = fallbacks.into_iter().collect();
        reasons.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let detail: Vec<String> = reasons
            .iter()
            .map(|(why, n)| format!("{why} {n}"))
            .collect();
        info!(
            "schemata: {} mutants in the schema, {} outside it{}",
            index.len(),
            reasons.iter().map(|r| r.1).sum::<usize>(),
            if detail.is_empty() {
                String::new()
            } else {
                format!(" ({})", detail.join(", "))
            }
        );

        let schema_json = mirror.plugin_dir.join("schema.json");
        let functions = parsed.functions;
        write_schema_json(&schema_json, &functions)?;
        let mut serve_args = vec![script.clone().into()];
        serve_args.extend(self.inner.serve_args(&mirror, &schema_json));
        Ok(Schema {
            pristine: RwLock::new(Pristine::take(&mirror.root, &mirror.project_root)),
            drifted: AtomicBool::new(false),
            drift_off: AtomicBool::new(false),
            restores: AtomicU32::new(0),
            empty_pauses: AtomicU32::new(0),
            confirmed: Mutex::new(HashMap::new()),
            serving: RwLock::new(()),
            schematized,
            isolation: env.isolation,
            mirror: Arc::new(mirror),
            index,
            serve_args,
            python,
            rstest: env.rstest,
            mem_cap: env.mem_cap,
            private_home: env.private_home,
            ready_timeout: env.baseline_timeout,
            // One slice per worker: built inside the run's rayon pool.
            verified: Chunks::new(rayon::current_num_threads()),
            template: OnceLock::new(),
            template_starting: AtomicBool::new(false),
            template_dead: AtomicBool::new(false),
            schema_json,
            functions: Mutex::new(functions),
            unimportable: RwLock::new(Vec::new()),
        })
    }

    /// Run `mutant` in this worker's template. `None` → run it on the spawn
    /// path instead (not in the schema, unsafe, or no usable template).
    fn serve(&self, mutant: &Arc<Mutant>, only: Option<&str>, all: bool) -> Result<Served, Normal> {
        let schema = self.schema().ok_or(Normal::NoSchema)?;
        let idx = *schema.index.get(&mutant.id).ok_or(Normal::Outside)?;
        let ids = self.inner.selection(mutant, only);
        let shown = super::show_commands().then(|| ids.clone());
        let served = self.serve_idx(schema, idx, ids, all)?;
        if let Some(tests) = shown {
            info!(
                ?tests,
                "test run for {}: a fork of the schemata template (its command is logged \
                 once) with FM_ACTIVE={idx}",
                mutant.id
            );
        }
        // A kill the same order reproduces with no mutant active: smart
        // ordering put an order-dependent test after one that breaks it
        // (fastapi: a module-level `dependency_overrides` test after
        // another app's). The spawn path would run that order again and
        // keep the false kill; the suite's own order judges the mutant.
        if served.unconfirmed && served.status.is_some() && only.is_none() {
            let again = self
                .inner
                .natural_selection(mutant)
                .and_then(|ids| self.serve_idx(schema, idx, Some(ids), all).ok())
                .filter(|again| !again.unconfirmed);
            if let Some(mut again) = again {
                again.reordered = true;
                return Ok(again);
            }
        }
        Ok(served)
    }

    /// Count a mutant sent down the spawn path, and why.
    fn ran_normally(&self, why: Normal) {
        self.spawned.fetch_add(1, Ordering::Relaxed);
        *lock_recover(&self.normal).entry(why).or_default() += 1;
    }

    fn serve_idx(
        &self,
        schema: &Schema,
        idx: u64,
        ids: Option<Vec<String>>,
        all: bool,
    ) -> Result<Served, Normal> {
        if schema.verified.failed() {
            return Err(Normal::CheckFailed);
        }
        if !put_back(schema) {
            return Err(Normal::TreeChanged);
        }
        let _serving = schema
            .serving
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        with_template(schema, |template| {
            // Until every slice of the suite has passed with no mutant active,
            // help check them, then run this mutant normally: no worker waits
            // on a slice another one is checking.
            if !schema.verified.passed() {
                // Check slices until none is left unclaimed: other workers
                // claim theirs side by side, and a small run that keeps few
                // workers busy still gets through all of them.
                while let Some(k) = schema.verified.claim() {
                    let ok = verify(template, (k, schema.verified.n), schema.ready_timeout);
                    schema.verified.finish(ok);
                }
                if !schema.verified.passed() {
                    return Ok(Some(Err(Normal::Checking)));
                }
            }
            if in_ranges(
                &schema
                    .unimportable
                    .read()
                    .unwrap_or_else(PoisonError::into_inner),
                idx,
            ) {
                return Ok(Some(Err(Normal::Unimportable)));
            }
            if template.is_unsafe(idx) {
                return Ok(Some(Err(Normal::Unsafe)));
            }
            // Out of time while still making progress: the template extends
            // the deadline, up to the ceiling.
            let mut served = template.request_extending(
                idx,
                ids.as_deref(),
                all,
                self.inner.timeout(),
                self.inner.timeout_ceiling(),
            )?;
            // A kill or a hang must be the mutant's doing.
            if served.status.is_some_and(|s| self.inner.killed(s))
                || (hung_in_a_test(&served) && too_slow(&served).is_none())
            {
                served.unconfirmed =
                    drifted(schema) || !self.confirm(schema, template, &served.ran);
                // Kills only: re-running a hang costs another full timeout.
                if !served.unconfirmed && served.status.is_some() {
                    served.unreproduced = !self.reproduces(template, idx, &served);
                }
            }
            Ok(Some(Ok(served)))
        })
        .unwrap_or(Err(Normal::NoTemplate))
    }

    /// Whether a kill or a hang is the mutant's: the same tests, in the same
    /// order, pass in a fork with no mutant active. For a hang, that is what
    /// spares it a second full timeout on the spawn path: a fork has already
    /// imported and collected, so where it ran out of time a cold run, given
    /// the same budget, would too. A test can fail or hang in a fork alone, from
    /// state another test module left behind while the template collected the
    /// suite (agent-library: a manifest scan at import emptied a registry that
    /// only a test's teardown restores) — a cold run never imports that
    /// module, so the kill would be false. Cached per test list: most kills
    /// come from the first selected test; [`put_back`] drops the failures,
    /// which drift may have caused.
    fn confirm(&self, schema: &Schema, template: &Template, ran: &[String]) -> bool {
        if let Some(&ok) = lock_recover(&schema.confirmed).get(ran) {
            return ok;
        }
        let run = template.request(0, Some(ran), false, self.inner.timeout());
        let ok = matches!(
            &run,
            Ok(s) if s.error.is_none() && s.status.is_some_and(|st| st.success())
        );
        if !ok {
            warn_unconfirmed(ran, &run);
        }
        lock_recover(&schema.confirmed).insert(ran.to_vec(), ok);
        ok
    }

    /// Whether a kill happens again, failing the same tests, when the tests
    /// that ran re-run in the same order with the mutant still active. A test that broke only
    /// because of something running at the same time won't break again
    /// (#349: forks share one copy of the project, so a test in one fork
    /// that briefly writes a file into it can break a `copytree` in
    /// another), and the no-mutant confirmation can't tell that apart from
    /// the mutant's doing. Under `-x` the killing test is usually the
    /// first, so this costs one short fork per kill.
    fn reproduces(&self, template: &Template, idx: u64, served: &Served) -> bool {
        let again = template.request(idx, Some(&served.ran), false, self.inner.timeout());
        // The same tests must fail: a mutant's kill is deterministic, while
        // a second clash would most likely break a different test.
        let ok = matches!(
            &again,
            Ok(s) if s.error.is_none()
                && s.status.is_some_and(|st| self.inner.killed(st))
                && s.result.failures == served.result.failures
        );
        if !ok {
            warn_unreproduced(served, &again);
        }
        ok
    }

    /// Whether any of `ids` fails, under `-x`, with entry `id` active: from
    /// the template when it can say, else from `spawn`, which runs the same
    /// tests the normal way. A kill is pytest's exit 1|2, confirmed as in
    /// [`Self::serve`]; a timeout is not a kill (as on the spawn path). A
    /// sample of "not killed" answers is re-run on `spawn`, whose answer
    /// stands, like [`Self::audit_normal`].
    pub(crate) fn probe(
        &self,
        id: &str,
        ids: &[String],
        spawn: impl FnOnce() -> Result<bool>,
    ) -> Result<bool> {
        let served = self.schema().ok_or(Normal::NoSchema).and_then(|schema| {
            let idx = *schema.index.get(id).ok_or(Normal::Outside)?;
            self.serve_idx(schema, idx, Some(ids.to_vec()), false)
        });
        let scored = served.and_then(|s| match unusable(&s) {
            Some(why) => Err(why),
            None if s.status.is_none_or(|st| matches!(st.code(), Some(0..=2))) => Ok(s),
            None => Err(Normal::OtherExit),
        });
        let killed = match scored {
            Ok(s) => s.status.is_some_and(|st| self.inner.killed(st)),
            Err(why) => {
                self.ran_normally(why);
                return spawn();
            }
        };
        self.served.fetch_add(1, Ordering::Relaxed);
        if killed || !self.audit_pick(id) {
            return Ok(killed);
        }
        self.audited.fetch_add(1, Ordering::Relaxed);
        let normal = spawn()?;
        if normal {
            self.disagreed.fetch_add(1, Ordering::Relaxed);
            warn!(
                "--schemata: {id} survives {} test(s) in a fork but not in a normal run; using \
                 the normal run. Please report this (and compare with --no-schemata).",
                ids.len()
            );
        }
        Ok(normal)
    }

    fn audit_pick(&self, id: &str) -> bool {
        !self.first_audited.swap(true, Ordering::Relaxed)
            || crate::filter::sample::score(AUDIT_SEED, id) < AUDIT_RATE
    }

    /// Re-run a survivor or a timeout from the schema the normal way; that
    /// run's verdict stands. A survivor the normal run detects, or a timeout
    /// it lets survive, means a fork made a test pass that a fresh process
    /// fails, or hung where a fresh process passes — worth a report. A
    /// timeout the normal run kills isn't: a mutant that dies near the budget
    /// (a runaway allocation hitting the memory cap) lands on either side
    /// run to run, and both count as detected.
    fn audit_normal(&self, mutant: &Arc<Mutant>, served: Served) -> Result<MutantOutcome> {
        self.audited.fetch_add(1, Ordering::Relaxed);
        let fork = if served.status.is_none() {
            "timeout"
        } else {
            "survived"
        };
        drop(served);
        let normal = self.inner.run(mutant)?;
        let detected = matches!(
            normal,
            MutantOutcome::Killed { .. } | MutantOutcome::TimedOut { .. }
        );
        let survived = matches!(normal, MutantOutcome::Survived { .. });
        if (fork == "survived" && detected) || (fork == "timeout" && survived) {
            self.disagreed.fetch_add(1, Ordering::Relaxed);
            warn!(
                "--schemata: {} is {fork} in a fork but {} in a normal run; using the normal run. \
                 Please report this (and compare with --no-schemata).",
                mutant.id,
                normal.status_label()
            );
        }
        Ok(normal)
    }
}

impl<R> Drop for SchemaRunner<R> {
    fn drop(&mut self) {
        let (served, spawned) = (*self.served.get_mut(), *self.spawned.get_mut());
        if served + spawned > 0 {
            let hangs = *self.hangs.get_mut();
            let why = by_reason(
                self.normal
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner),
            );
            info!(
                "schemata: {served} mutants run from the schema ({hangs} timed out), {spawned} run \
                 normally{}",
                if why.is_empty() {
                    String::new()
                } else {
                    format!(" ({why})")
                }
            );
        }
        let (audited, disagreed) = (*self.audited.get_mut(), *self.disagreed.get_mut());
        if audited > 0 {
            info!(
                "schemata: audit re-ran {audited} survivor(s)/timeout(s) the normal way; \
                 {} agreed, {disagreed} didn't",
                audited - disagreed
            );
        }
    }
}

/// The schematize helper's input, and the mirror files it rewrites. A mutant
/// in a file outside the mirrored project is left out (it runs normally).
fn schema_input(
    mirror: &Mirror,
    mutants: &[SchemaEntry],
) -> (Vec<serde_json::Value>, HashSet<PathBuf>) {
    let mut input = Vec::with_capacity(mutants.len());
    let mut schematized = HashSet::new();
    for m in mutants {
        let Some(rel) = mirror
            .target_for(&m.file)
            .ok()
            .and_then(|t| t.strip_prefix(&mirror.root).ok().map(Path::to_path_buf))
        else {
            continue;
        };
        input.push(m.to_json(&rel));
        schematized.insert(rel);
    }
    (input, schematized)
}

/// Run slice `chunk = (k, n)` of the suite on the schema with no mutant
/// active (every slice, across the workers, covers the suite), every test even
/// past a failure. Tests that fail, crash or hang here don't turn schemata
/// off: a kill from the schema only stands once the same tests pass with no
/// mutant active ([`SchemaRunner::confirm`]), and neither does a timeout, so
/// they just cost those mutants a normal run. This reports them, and resumes a slice past a test
/// that took its child down (a crash: macOS DNS, proxy and Kerberos frameworks
/// aren't fork-safe; or a hang). Only a broken helper (a traceback) fails it.
fn verify(template: &Template, chunk: (usize, usize), timeout: Duration) -> bool {
    let mut req = serde_json::json!({"idx": 0, "chunk": chunk, "all": true});
    let (mut failing, mut lost, mut why) = (Vec::new(), Vec::new(), HashMap::new());
    let result = loop {
        match template.send(&req, timeout) {
            Ok(s) if s.error.is_none() => {
                failing.extend(s.result.failures.iter().cloned());
                why.extend(s.why);
                let died = s.status.is_none_or(crash_signal);
                match s.result.unfinished {
                    // A repeat means the resume didn't skip it: stop there.
                    Some(test) if died && !lost.contains(&test) => {
                        req["after"] = test.clone().into();
                        lost.push(test);
                    }
                    _ => break Ok(()),
                }
            }
            Ok(s) => break Err(s.error.unwrap_or_default()),
            Err(e) => break Err(format!("{e:#}")),
        }
    };
    failing.retain(|t| !lost.contains(t));
    if !failing.is_empty() || !lost.is_empty() {
        info!(
            "schemata: with no mutant active, {} test(s) fail and {} crash or hang in a forked \
             run ({}); mutants they kill run normally{}",
            failing.len(),
            lost.len(),
            some_ids(&failing.iter().chain(&lost).cloned().collect::<Vec<_>>()),
            failure_reasons(&failing, &why)
        );
    }
    match result {
        Ok(()) => true,
        Err(why) => {
            // Once: with the check split across workers, several slices can fail.
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                warn!("--schemata: the schema helper failed checking the suite ({why}); running every mutant normally. Please report this.");
            }
            false
        }
    }
}

/// Whether a schema this small pays for its template. Until the template has
/// imported and collected the suite, workers run mutants the normal way, so
/// a run with only a couple of mutants per worker finishes before it serves
/// any: the template and its no-mutant check would be pure overhead (a
/// `--diff-only` PR touching a few lines).
fn worth_a_template(in_schema: usize, workers: usize) -> bool {
    in_schema >= 2 * workers
}

/// The no-mutant check, split into one slice of the suite per worker so no
/// worker runs the whole suite while the rest wait (typer: ~60 s).
struct Chunks {
    n: usize,
    next: AtomicUsize,
    done: AtomicUsize,
    failed: AtomicBool,
}

impl Chunks {
    fn new(n: usize) -> Self {
        Self {
            n: n.max(1),
            next: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            failed: AtomicBool::new(false),
        }
    }

    /// A slice nobody has checked yet, if any.
    fn claim(&self) -> Option<usize> {
        let k = self.next.fetch_add(1, Ordering::AcqRel);
        (k < self.n).then_some(k)
    }

    fn finish(&self, ok: bool) {
        if !ok {
            self.failed.store(true, Ordering::Release);
        }
        self.done.fetch_add(1, Ordering::AcqRel);
    }

    /// Every slice checked, none failed.
    fn passed(&self) -> bool {
        !self.failed() && self.done.load(Ordering::Acquire) >= self.n
    }

    fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
}

/// The distinct first lines of `failing`'s errors, most common first:
/// "; failures: MemoryError (95), AssertionError: … (2)". Empty when none
/// came with one.
fn failure_reasons(failing: &[String], why: &HashMap<String, String>) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for test in failing {
        if let Some(w) = why.get(test) {
            *counts.entry(w.as_str()).or_default() += 1;
        }
    }
    if counts.is_empty() {
        return String::new();
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let shown: Vec<String> = counts
        .iter()
        .take(5)
        .map(|(w, n)| format!("{w} ({n})"))
        .collect();
    let more = counts.len().saturating_sub(5);
    format!(
        "; failures: {}{}",
        shown.join(", "),
        if more > 0 {
            format!(", {more} other(s)")
        } else {
            String::new()
        }
    )
}

/// How much room `--max-memory` leaves a fork: `RLIMIT_DATA` counts what the
/// child inherits from the template (the whole suite imported), so a test
/// gets `cap - data`, less than a normal run of it would. `(warn, message)`;
/// a warning under [`FORK_HEADROOM_WARN`].
fn fork_headroom(data: u64, cap: u64) -> (bool, String) {
    const MIB: u64 = 1 << 20;
    let left = cap.saturating_sub(data);
    let msg = format!(
        "schemata: the template holds {} MiB, which each fork's --max-memory cap of {} MiB \
         counts; {} MiB left per mutant",
        data / MIB,
        cap / MIB,
        left / MIB
    );
    (left < FORK_HEADROOM_WARN, msg)
}

/// Below this much room under the cap (see [`fork_headroom`]), tests that
/// allocate fail in a fork with `MemoryError` where a normal run passes.
const FORK_HEADROOM_WARN: u64 = 1 << 30;

/// Whether a served run can stand as the mutant's verdict. The schema has no
/// say over a child that broke itself (exit 3 with a traceback) or a selection
/// the template didn't collect (exit 4: pytest would have been asked for ids
/// outside the tests path); the spawn path answers those.
fn usable(served: &Served) -> bool {
    unusable(served).is_none()
}

/// Why `served` can't stand as the verdict (see [`usable`]); `None` when it can.
fn unusable(served: &Served) -> Option<Normal> {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if let Some(tb) = &served.error {
        if !WARNED.swap(true, Ordering::Relaxed) {
            warn!("--schemata: a forked run failed internally; running such mutants normally. First failure:\n{tb}");
        }
        return Some(Normal::ChildBroke);
    }
    // A crashed child (a fork-unsafe system framework, macOS) isn't the
    // mutant's verdict either: pytest scores a signal death as a kill.
    // A timeout is one only inside a test whose run confirmation reproduced
    // with no mutant active; a hang before any test began (collection, the
    // helper) has nothing to confirm, so the spawn path decides.
    if served.status.is_none() && !hung_in_a_test(served) {
        Some(Normal::HungOutsideTest)
    } else if served.unconfirmed {
        Some(Normal::Unconfirmed)
    } else if served.unreproduced {
        Some(Normal::NotReproduced)
    } else if served.status.is_some_and(crash_signal) {
        Some(Normal::Crashed)
    } else if served.status.and_then(|s| s.code()) == Some(4) {
        Some(Normal::NotCollected)
    } else {
        None
    }
}

/// Timed out (the child was killed) while running a test.
fn hung_in_a_test(served: &Served) -> bool {
    served.status.is_none() && served.error.is_none() && served.result.unfinished.is_some()
}

/// A run that ran out of its extended time still making progress: too slow
/// to decide (see [`super::stall`]). With the extended budget.
fn too_slow(served: &Served) -> Option<(super::stall::Stall, Duration)> {
    served.stall.filter(|(s, total)| s.slow(*total))
}

/// Whether the shared mirror has drifted from its build (see
/// [`Schema::pristine`]); checked after each kill or hang, since a test that
/// fails midway is what skips its cleanup. Drift is put back before the next
/// request (see [`put_back`]).
fn drifted(schema: &Schema) -> bool {
    if schema.drifted.load(Ordering::Acquire) || schema.drift_off.load(Ordering::Acquire) {
        return true;
    }
    let pristine = schema
        .pristine
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    if pristine.drift().is_empty() {
        return false;
    }
    schema.drifted.store(true, Ordering::Release);
    true
}

/// Put drift in the shared mirror back once no fork is running, so one test
/// that skipped its cleanup under one mutant doesn't cost every later mutant
/// the schema. False when it can't be (a schematized file drifted, the
/// restore failed, or [`MAX_RESTORES`] or [`MAX_EMPTY_PAUSES`] ran out): the
/// rest run normally.
fn put_back(schema: &Schema) -> bool {
    if schema.drift_off.load(Ordering::Acquire) {
        return false;
    }
    if !schema.drifted.load(Ordering::Acquire) {
        return true;
    }
    // Waits out every request in flight; none starts meanwhile.
    let _quiet = schema
        .serving
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if !schema.drifted.load(Ordering::Acquire) || schema.drift_off.load(Ordering::Acquire) {
        return !schema.drift_off.load(Ordering::Acquire); // another worker got here first
    }
    // A confirmation that failed may have failed on the drift: ask again.
    lock_recover(&schema.confirmed).retain(|_, ok| *ok);
    let mut pristine = schema
        .pristine
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let drift = pristine.drift();
    if drift.is_empty() {
        // Seen mid-run (another fork's temp file), gone by now: nothing to
        // put back, so it costs no restore, but the pause still cost every
        // worker its wait.
        if schema.empty_pauses.fetch_add(1, Ordering::Relaxed) < MAX_EMPTY_PAUSES {
            schema.drifted.store(false, Ordering::Release);
            return true;
        }
        warn!(
            "--schemata: tests keep changing files inside the project tree while they run, \
             and each check for them waits out every fork ({MAX_EMPTY_PAUSES} times so far), \
             so the remaining mutants run normally"
        );
        schema.drift_off.store(true, Ordering::Release);
        return false;
    }
    let shown: Vec<_> = drift
        .iter()
        .take(5)
        .map(|p| p.display().to_string())
        .collect();
    let built = drift
        .iter()
        .find(|p| schema.schematized.iter().any(|s| s.starts_with(p)));
    let why = if let Some(p) = built {
        Some(format!("{} holds the schema", p.display()))
    } else if schema.restores.fetch_add(1, Ordering::Relaxed) >= MAX_RESTORES {
        Some(format!("put back {MAX_RESTORES} times already"))
    } else {
        pristine
            .restore(&schema.mirror.project_root, schema.isolation)
            .err()
            .map(|e| format!("{e:#}"))
    };
    let shown = shown.join(", ");
    match why {
        None => {
            warn!(
                "--schemata: tests changed files inside the project tree and didn't put them back \
                 ({shown}); fermut put them back, so forks keep running from the schema"
            );
            schema.drifted.store(false, Ordering::Release);
            true
        }
        Some(why) => {
            warn!(
                "--schemata: tests changed files inside the project tree and didn't put them back \
                 ({shown}); forks share one copy of it and it can't be put back ({why}), so the \
                 remaining mutants run normally"
            );
            schema.drift_off.store(true, Ordering::Release);
            false
        }
    }
}

fn warn_unreproduced(served: &Served, again: &Result<Served>) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        warn!("--schemata: {}", unreproduced_message(served, again));
    }
}

fn unreproduced_message(served: &Served, again: &Result<Served>) -> String {
    let failed = if served.result.failures.is_empty() {
        "a test".to_string()
    } else {
        some_ids(&served.result.failures)
    };
    let rerun = match again {
        Ok(s) if s.error.is_none() && s.status.is_some_and(|st| st.success()) => {
            "passed".to_string()
        }
        again => format!("didn't fail the same way ({})", unconfirmed_cause(again)),
    };
    format!(
        "{failed} failed with a mutant active{}, and re-run with it the same tests \
         {rerun}; such kills run normally. Forks share one copy of the project: a \
         test that writes files into it, even briefly, can break tests running at \
         the same time in other forks (use tmp_path for files tests write)",
        failure_reasons(&served.result.failures, &served.why)
    )
}

fn warn_unconfirmed(ran: &[String], run: &Result<Served>) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        warn!(
            "--schemata: {}, run after {} test(s) in a forked run with no mutant active; \
             mutants such tests kill or hang run normally",
            unconfirmed_cause(run),
            ran.len()
        );
    }
}

/// What went wrong in a no-mutant confirmation run: the tests that failed
/// and why, the test it hung in, or how the run itself broke.
fn unconfirmed_cause(run: &Result<Served>) -> String {
    match run {
        Err(e) => format!("the run got no answer ({e:#})"),
        Ok(s) if s.error.is_some() => format!(
            "the forked run broke ({})",
            s.error
                .as_deref()
                .unwrap_or_default()
                .trim()
                .lines()
                .last()
                .unwrap_or_default()
        ),
        Ok(s) if !s.result.failures.is_empty() => format!(
            "{} fail{}",
            some_ids(&s.result.failures),
            failure_reasons(&s.result.failures, &s.why)
        ),
        Ok(s) => match (&s.result.unfinished, s.status) {
            (Some(test), _) => format!("{test} hangs"),
            (None, Some(st)) => format!("the run exited {st}"),
            (None, None) => "the run timed out before any test".to_string(),
        },
    }
}

/// `ids` for a log line: the first ten, then how many more.
fn some_ids(ids: &[String]) -> String {
    const SHOWN: usize = 10;
    let head = ids[..ids.len().min(SHOWN)].join(", ");
    match ids.len().saturating_sub(SHOWN) {
        0 => head,
        more => format!("{head} and {more} more"),
    }
}

/// Died of a crash signal. A timeout's kill isn't one: a timed-out run has no
/// status at all.
fn crash_signal(status: ExitStatus) -> bool {
    matches!(
        status.signal(),
        Some(
            libc::SIGSEGV
                | libc::SIGBUS
                | libc::SIGABRT
                | libc::SIGILL
                | libc::SIGFPE
                | libc::SIGTRAP
        )
    )
}

impl<R: SchemaInner> Runner for SchemaRunner<R> {
    fn prepare(&self, mutants: &[Arc<Mutant>]) -> Result<()> {
        *lock_recover(&self.mutants) = mutants.iter().map(|m| m.as_ref().into()).collect();
        Ok(())
    }

    fn set_timeout(&mut self, timeout: Duration) {
        self.inner.set_timeout(timeout);
    }

    fn set_memory_cap(&mut self, bytes: u64) {
        self.inner.set_memory_cap(bytes);
    }

    // The inner runner's only: the schema's own baseline timeout also bounds
    // the template's ready time, which the probe must not shorten.
    fn set_baseline_timeout(&mut self, timeout: Duration) {
        self.inner.set_baseline_timeout(timeout);
    }

    fn set_baseline_ids(&mut self, ids: Vec<String>) {
        self.inner.set_baseline_ids(ids);
    }

    fn run(&self, mutant: &Arc<Mutant>) -> Result<MutantOutcome> {
        let all = self.inner.record_all();
        match self
            .serve(mutant, None, all)
            .and_then(|s| unusable(&s).map_or(Ok(s), Err))
        {
            Ok(served) => {
                self.served.fetch_add(1, Ordering::Relaxed);
                let timed_out = served.status.is_none();
                if timed_out {
                    self.hangs.fetch_add(1, Ordering::Relaxed);
                }
                if let Some((s, total)) = too_slow(&served) {
                    let outcome = self.inner.served_outcome(mutant, &served, true);
                    return Ok(s.settle(mutant, outcome, total));
                }
                let survived = served.status.and_then(|s| s.code()) == Some(0);
                if (survived || timed_out) && !served.reordered && self.audit_pick(&mutant.id) {
                    return self.audit_normal(mutant, served);
                }
                Ok(self.inner.served_outcome(mutant, &served, true))
            }
            Err(why) => {
                self.ran_normally(why);
                self.inner.run(mutant)
            }
        }
    }

    fn run_tests(&self, mutant: &Arc<Mutant>, tests: &[String]) -> Result<Option<MutantOutcome>> {
        // A delta is a handful of tests: a normal run, not worth a fork.
        self.inner.run_tests(mutant, tests)
    }

    fn audit(&self, mutant: &Arc<Mutant>, killer: &str) -> Result<Option<MutantOutcome>> {
        match self.serve(mutant, Some(killer), false) {
            Ok(served) if usable(&served) => {
                Ok(Some(self.inner.served_outcome(mutant, &served, false)))
            }
            _ => self.inner.audit(mutant, killer),
        }
    }

    fn baseline(&self) -> Result<BaselineStatus> {
        self.inner.baseline()
    }

    fn baseline_deselection(&self) -> Option<super::Deselection> {
        self.inner.baseline_deselection()
    }

    fn take_kill_records(&self) -> Vec<crate::kill_order::KillRecord> {
        self.inner.take_kill_records()
    }

    fn take_kill_sets(&self) -> Vec<super::kill_sets::KillSetRecord> {
        self.inner.take_kill_sets()
    }
}

/// Run `cmd` with `input` on stdin; its stdout on success.
fn run_with_stdin(mut cmd: Command, input: &[u8]) -> Result<Vec<u8>> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting the schemata helper")?;
    let mut stdin = child.stdin.take().context("helper stdin")?;
    let input = input.to_vec();
    // Feed stdin from a thread: a large input can fill the pipe while the
    // helper is blocked writing stdout we haven't started reading.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child
        .wait_with_output()
        .context("waiting for the schemata helper")?;
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("stdin writer panicked"))??;
    if !out.status.success() {
        bail!(
            "schemata helper exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// One forked run, as the template reported it.
pub(crate) struct Served {
    /// `None` when it timed out (the child was killed).
    status: Option<ExitStatus>,
    result: RunResult,
    wall: Duration,
    /// Traceback when the child itself broke rather than a test failing.
    error: Option<String>,
    /// The tests the child ran, in order.
    ran: Vec<String>,
    /// First line of each failed test's error.
    why: HashMap<String, String>,
    /// A kill or hang that the same tests reproduce with no mutant active:
    /// not the mutant's doing (see [`SchemaRunner::confirm`]).
    unconfirmed: bool,
    /// A kill that didn't happen again when the same tests re-ran with the
    /// mutant active (see [`SchemaRunner::reproduces`]).
    unreproduced: bool,
    /// Re-run in coverage order after the selected order failed with no
    /// mutant active; the spawn path can't stand in for it (it reorders).
    reordered: bool,
    /// How a run the template gave more time (see [`super::stall`]) ran out
    /// of it, with the extended budget; `None` unless it was extended and
    /// timed out.
    stall: Option<(super::stall::Stall, Duration)>,
}

#[derive(Deserialize)]
struct Ready {
    ready: bool,
    #[serde(default, rename = "unsafe")]
    unsafe_ranges: Vec<(u64, u64)>,
    #[serde(default)]
    error: Option<String>,
    /// Third-party daemon threads the template allowed (name and code).
    #[serde(default)]
    threads: Vec<String>,
    /// The template's private writable memory (Linux): every fork inherits
    /// it, and its `RLIMIT_DATA` cap counts it.
    #[serde(default)]
    data: Option<u64>,
    /// On a refusal: the schematized files in the traceback of the first
    /// collection error.
    #[serde(default)]
    files: Vec<PathBuf>,
}

/// A template that refused to serve, and the schematized files it blames.
#[derive(Debug)]
struct Refused {
    message: String,
    files: Vec<PathBuf>,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// Read only to keep replies in step: the template does any killing.
#[derive(Deserialize)]
struct Pid {
    pid: u32,
}

#[derive(Deserialize)]
struct Done {
    status: i32,
    #[serde(default)]
    timed_out: bool,
    #[serde(default)]
    failed: Vec<String>,
    #[serde(default)]
    test_secs: f64,
    #[serde(default)]
    unfinished: Option<String>,
    #[serde(default)]
    unfinished_since: Option<f64>,
    /// The total budget the template extended a slow run to.
    #[serde(default)]
    extended: Option<f64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    ran: Vec<String>,
    #[serde(default)]
    why: HashMap<String, String>,
    #[serde(default)]
    out: Option<String>,
}

/// The template process every worker shares, and the protocol over its
/// stdio: requests carry an id, the template forks each at once and answers
/// with that id, so many children run side by side under one parent that
/// imported and collected the suite once.
struct Template {
    child: Mutex<Child>,
    /// Memory cap the watchdog holds each forked child to (macOS; on Linux
    /// the child sets its own rlimit).
    mem_cap: Option<u64>,
    /// `None` once [`Drop`] closed it: EOF tells the template to stop.
    stdin: Mutex<Option<ChildStdin>>,
    /// Requests waiting on an answer, by id; the reader thread routes lines to
    /// them and drops them all when the template exits.
    waiting: Arc<Mutex<HashMap<u64, mpsc::Sender<String>>>>,
    next_id: AtomicU64,
    /// Index ranges of functions that ran inside the template before forking.
    unsafe_ranges: Vec<(u64, u64)>,
    /// The schema's mirror; node ids are mapped in and out of it.
    mirror: Arc<Mirror>,
    /// The template's stderr (and its children's), for [`Self::post_mortem`].
    log: tempfile::NamedTempFile,
}

/// Set on the macOS template, from its start, so forked children never reach
/// system code that isn't fork-safe. A value the user exports wins.
const MACOS_FORK_ENV: &[(&str, &str)] = &[
    // Unified logging: a child that reads a system preference (PDFium's
    // CoreGraphics, psycopg's Kerberos) dies in `_os_log_preferences_refresh`.
    ("OS_ACTIVITY_MODE", "disable"),
    // libpq negotiates GSS encryption when the user holds Kerberos tickets,
    // and that init segfaults in a fork (`connect_start`): healthchecks on
    // Postgres crashed 12/12 forks, 0/12 with this. Test databases don't need
    // GSS encryption.
    ("PGGSSENCMODE", "disable"),
];

fn set_unless_exported(cmd: &mut Command, vars: &[(&str, &str)], exported: impl Fn(&str) -> bool) {
    for (key, value) in vars {
        if !exported(key) {
            cmd.env(key, value);
        }
    }
}

impl Template {
    fn start(schema: &Schema) -> Result<Self> {
        let mut cmd = Command::new(&schema.python);
        cmd.args(&schema.serve_args);
        configure_mirror_cmd(&mut cmd, &schema.mirror, schema.private_home)?;
        cmd.env_remove("FM_ACTIVE");
        if schema.rstest {
            cmd.env(RSTEST_ENV, "1");
        }
        if cfg!(target_os = "macos") {
            set_unless_exported(&mut cmd, MACOS_FORK_ENV, |k| std::env::var_os(k).is_some());
        }
        // The template stays uncapped; each forked child caps itself.
        match schema.mem_cap {
            Some(bytes) => cmd.env(super::memory::CAP_ENV, bytes.to_string()),
            None => cmd.env_remove(super::memory::CAP_ENV),
        };
        super::log_command("the schemata template", &cmd);
        let log = tempfile::NamedTempFile::new_in(&schema.mirror.plugin_dir)
            .context("creating template log")?;
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log.as_file().try_clone()?)
            .spawn()
            .context("starting a schemata template")?;
        let stdin = child.stdin.take().context("template stdin")?;
        let stdout = child.stdout.take().context("template stdout")?;
        let waiting: Arc<Mutex<HashMap<u64, mpsc::Sender<String>>>> = Arc::default();
        let (ready_tx, ready_rx) = mpsc::channel();
        let routes = Arc::clone(&waiting);
        std::thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            if let Some(Ok(line)) = lines.next() {
                let _ = ready_tx.send(line);
            }
            for line in lines {
                let Ok(line) = line else { break };
                let id = serde_json::from_str::<Routed>(&line)
                    .ok()
                    .and_then(|r| r.id);
                if let Some(tx) = id.and_then(|id| lock_recover(&routes).get(&id).cloned()) {
                    let _ = tx.send(line);
                }
            }
            lock_recover(&routes).clear(); // every waiter sees the exit
        });
        let stderr_tail = || tail(&std::fs::read_to_string(log.path()).unwrap_or_default(), 40);
        let line = recv(&ready_rx, schema.ready_timeout).with_context(|| {
            format!(
                "template never became ready; its stderr:\n{}",
                stderr_tail()
            )
        })?;
        let ready: Ready =
            serde_json::from_str(&line).context("parsing the template's ready line")?;
        if !ready.ready {
            // pytest says why it stopped (usage error, conftest import
            // failure) on stderr; stdout went to /dev/null.
            let error = ready.error.unwrap_or_default();
            let message = match stderr_tail() {
                t if t.trim().is_empty() => format!("template refused: {error}"),
                t => format!("template refused: {error}; its stderr:\n{t}"),
            };
            return Err(Refused {
                message,
                files: ready.files,
            }
            .into());
        }
        if let (Some(data), Some(cap)) = (ready.data, schema.mem_cap) {
            match fork_headroom(data, cap) {
                (true, msg) => warn!(
                    "--{msg}: tests that allocate may fail in a fork with MemoryError; \
                     raise --max-memory / max_memory"
                ),
                (false, msg) => info!("{msg}"),
            }
        }
        if !ready.threads.is_empty() {
            info!(
                "schemata: forking beside third-party daemon thread(s): {}",
                ready.threads.join(", ")
            );
        }
        debug!(unsafe_ranges = ?ready.unsafe_ranges, "template ready");
        Ok(Self {
            child: Mutex::new(child),
            mem_cap: schema.mem_cap,
            stdin: Mutex::new(Some(stdin)),
            waiting,
            next_id: AtomicU64::new(0),
            unsafe_ranges: ready.unsafe_ranges,
            mirror: Arc::clone(&schema.mirror),
            log,
        })
    }

    /// How the template ended, for the warning when it stops answering: its
    /// exit status (an OOM kill shows as SIGKILL) and its stderr's tail.
    fn post_mortem(&self) -> String {
        let mut status = None;
        for _ in 0..20 {
            status = lock_recover(&self.child).try_wait().ok().flatten();
            if status.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let status = status.map_or("; it is still running".to_string(), |s| {
            format!("; it exited ({s})")
        });
        let stderr = tail(
            &std::fs::read_to_string(self.log.path()).unwrap_or_default(),
            40,
        );
        if stderr.trim().is_empty() {
            status
        } else {
            format!("{status}; its stderr:\n{stderr}")
        }
    }

    fn is_unsafe(&self, idx: u64) -> bool {
        in_ranges(&self.unsafe_ranges, idx)
    }

    fn request(
        &self,
        idx: u64,
        ids: Option<&[String]>,
        all: bool,
        timeout: Duration,
    ) -> Result<Served> {
        self.request_extending(idx, ids, all, timeout, timeout)
    }

    /// [`Self::request`], where the template may extend a run still making
    /// progress at `timeout` up to `ceiling` in all (see [`super::stall`]).
    fn request_extending(
        &self,
        idx: u64,
        ids: Option<&[String]>,
        all: bool,
        timeout: Duration,
        ceiling: Duration,
    ) -> Result<Served> {
        let mut req = serde_json::json!({"idx": idx, "ids": ids, "all": all});
        if ceiling > timeout {
            req["ceiling"] = ceiling.as_secs_f64().into();
        }
        self.send(&req, timeout)
    }

    fn send(&self, req: &serde_json::Value, timeout: Duration) -> Result<Served> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        lock_recover(&self.waiting).insert(id, tx);
        let answer = self.exchange(id, req, &rx, timeout);
        lock_recover(&self.waiting).remove(&id);
        answer
    }

    fn exchange(
        &self,
        id: u64,
        req: &serde_json::Value,
        rx: &Receiver<String>,
        timeout: Duration,
    ) -> Result<Served> {
        let mut req = req.clone();
        req["id"] = id.into();
        // The template kills a child past `timeout` itself: it alone knows the
        // child isn't reaped yet, so its group id can't have been recycled.
        req["timeout"] = timeout.as_secs_f64().into();
        // The sending worker's test-DB name, as its spawns get it: children
        // run side by side, so the template's own would be shared.
        if let Some(suffix) = super::db_suffix() {
            req["db_suffix"] = suffix.into();
        }
        // Ids as pytest names them in the mirror (parametrize ids can embed
        // the project path), and results mapped back, as on the spawn path.
        let into_mirror = |v: &serde_json::Value| -> Option<serde_json::Value> {
            v.as_str().map(|id| self.mirror.id_into_mirror(id).into())
        };
        if let Some(ids) = req["ids"].as_array_mut() {
            for v in ids.iter_mut() {
                if let Some(mapped) = into_mirror(v) {
                    *v = mapped;
                }
            }
        }
        if let Some(mapped) = into_mirror(&req["after"]) {
            req["after"] = mapped;
        }
        {
            let mut guard = lock_recover(&self.stdin);
            let stdin = guard.as_mut().context("the template was stopped")?;
            writeln!(stdin, "{req}").context("sending a request")?;
            stdin.flush().context("sending a request")?;
        }
        let pid: Pid =
            serde_json::from_str(&recv(rx, FORK_TIMEOUT)?).context("parsing the fork reply")?;
        let started = Instant::now();
        let watch = super::memory::watch(pid.pid, self.mem_cap);
        // An extended run may take up to its ceiling.
        let most = req["ceiling"]
            .as_f64()
            .map_or(timeout, |c| timeout.max(Duration::from_secs_f64(c)));
        let line = recv(rx, most + REAP_GRACE)?;
        drop(watch);
        let wall = started.elapsed();
        let done: Done = serde_json::from_str(&line).context("parsing the run result")?;
        // The template answers right after the kill: stopped ≈ now.
        let stall = done.extended.filter(|_| done.timed_out).map(|total| {
            let s = super::stall::Stall::new(
                done.unfinished_since,
                std::time::SystemTime::now(),
                done.ran.len(),
                req["ids"].as_array().map_or(0, Vec::len),
            );
            (s, Duration::from_secs_f64(total))
        });
        let from_mirror = |id: String| self.mirror.text_from_mirror(&id);
        Ok(Served {
            status: (!done.timed_out).then(|| ExitStatus::from_raw(done.status)),
            result: RunResult {
                failures: done.failed.into_iter().map(from_mirror).collect(),
                killer_output: done.out,
                unfinished: done.unfinished.map(from_mirror),
                test_secs: done.test_secs,
                ..RunResult::default()
            },
            wall,
            error: done.error,
            ran: done.ran.into_iter().map(from_mirror).collect(),
            why: done
                .why
                .into_iter()
                .map(|(id, why)| (from_mirror(id), why))
                .collect(),
            unconfirmed: false,
            unreproduced: false,
            reordered: false,
            stall,
        })
    }
}

/// Just enough of a template line to route it.
#[derive(Deserialize)]
struct Routed {
    id: Option<u64>,
}

fn recv(rx: &Receiver<String>, timeout: Duration) -> Result<String> {
    match rx.recv_timeout(timeout) {
        Ok(line) => Ok(line),
        Err(RecvTimeoutError::Timeout) => bail!("no answer within {timeout:?}"),
        Err(RecvTimeoutError::Disconnected) => bail!("the template exited"),
    }
}

impl Drop for Template {
    fn drop(&mut self) {
        // EOF on stdin ends it cleanly: it SIGKILLs its running children's
        // groups first. Killed outright, it couldn't, and a child in a hanging
        // mutant would spin forever. The kill covers a wedged template.
        drop(
            self.stdin
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        let child = self.child.get_mut().unwrap_or_else(PoisonError::into_inner);
        let deadline = Instant::now() + STOP_GRACE;
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Run `f` on the shared template, which the first worker to ask starts while
/// the others run their mutants normally instead of waiting on it. `None` →
/// run the mutant on the spawn path. A template that failed to start, or whose
/// request failed (it may be wedged), is off for the rest of the run: one bad
/// environment costs one warning, not a retry per mutant.
fn with_template<T>(schema: &Schema, f: impl FnOnce(&Template) -> Result<Option<T>>) -> Option<T> {
    if schema.template_dead.load(Ordering::Acquire) {
        return None;
    }
    let template = match schema.template.get() {
        Some(t) => t.as_ref()?,
        None => {
            if schema.template_starting.swap(true, Ordering::AcqRel) {
                return None;
            }
            let started = start_putting_back(schema)
                .map_err(|e| {
                    warn_once(&format!(
                        "the template couldn't start, running every mutant normally: {e:#}"
                    ));
                })
                .ok();
            let _ = schema.template.set(started);
            schema.template.get()?.as_ref()?
        }
    };
    match f(template) {
        Ok(out) => out,
        Err(e) => {
            // Only the first worker pays for the post-mortem (up to 1 s
            // polling a template that may still be alive); the rest would
            // build a warning `warn_once` drops while holding `serving`.
            if !schema.template_dead.swap(true, Ordering::AcqRel) {
                warn_once(&format!(
                    "the template stopped answering, running the remaining mutants normally: {e:#}{}",
                    template.post_mortem()
                ));
            }
            None
        }
    }
}

/// [`Template::start`], and when the template refuses blaming schematized
/// files (code that reads its own source while importing sees every mutant's
/// variant there), put those back as the project has them and start again: one
/// such file costs its own mutants a normal run, not the whole schema.
fn start_putting_back(schema: &Schema) -> Result<Template> {
    let mut tries = 0;
    loop {
        let e = match Template::start(schema) {
            Ok(t) => return Ok(t),
            Err(e) => e,
        };
        let files = match e.downcast_ref::<Refused>() {
            Some(r) if !r.files.is_empty() && tries < MAX_UNSCHEMATIZE => r.files.clone(),
            _ => return Err(e),
        };
        tries += 1;
        let (put_back, n) = unschematize(schema, &files).with_context(|| format!("{e:#}"))?;
        if put_back == 0 {
            return Err(e);
        }
        let first = e.to_string();
        let first = first.lines().take(8).collect::<Vec<_>>().join("\n");
        warn!(
            "--schemata: the template couldn't import the schema; running {n} mutant(s) of {} \
             normally and starting it again: {first}",
            files
                .iter()
                .filter_map(|f| mirror_rel(schema, f))
                .map(|f| f.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

/// Put `files` (realpaths in the mirror) back as the project has them and drop
/// them from the schema the template reads; their mutants spawn from now on.
/// Returns how many files it put back and how many mutants that moves.
fn unschematize(schema: &Schema, files: &[PathBuf]) -> Result<(usize, u64)> {
    let mut functions = lock_recover(&schema.functions);
    let mut unimportable = schema
        .unimportable
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let (mut put_back, mut moved) = (0, 0);
    for file in files {
        let Some(rel) = mirror_rel(schema, file) else {
            continue;
        };
        let Some(fns) = functions.remove(&file.to_string_lossy().into_owned()) else {
            continue;
        };
        // Reflink and hardlink won't overwrite: drop the schematized copy first.
        let at = schema.mirror.root.join(&rel);
        std::fs::remove_file(&at).with_context(|| format!("removing {}", at.display()))?;
        super::clone_file(
            &schema.mirror.project_root.join(&rel),
            &at,
            schema.isolation,
        )?;
        put_back += 1;
        for f in fns.as_array().into_iter().flatten() {
            if let (Some(lo), Some(hi)) = (f[1].as_u64(), f[2].as_u64()) {
                unimportable.push((lo, hi));
                moved += hi - lo + 1;
            }
        }
    }
    write_schema_json(&schema.schema_json, &functions)?;
    *schema
        .pristine
        .write()
        .unwrap_or_else(PoisonError::into_inner) =
        Pristine::take(&schema.mirror.root, &schema.mirror.project_root);
    Ok((put_back, moved))
}

/// `file`, a realpath the template reported, relative to the mirror root
/// (which may itself be a symlinked path: macOS `/var` → `/private/var`).
fn mirror_rel(schema: &Schema, file: &Path) -> Option<PathBuf> {
    let root = &schema.mirror.root;
    let real = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
    file.strip_prefix(&real)
        .or_else(|_| file.strip_prefix(root))
        .ok()
        .map(Path::to_path_buf)
}

fn write_schema_json(
    path: &Path,
    functions: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    std::fs::write(
        path,
        serde_json::to_vec(&serde_json::json!({"functions": functions}))?,
    )
    .with_context(|| format!("writing {}", path.display()))
}

fn warn_once(msg: &str) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        warn!("--schemata: {msg}");
    }
}

fn in_ranges(ranges: &[(u64, u64)], idx: u64) -> bool {
    ranges.iter().any(|&(lo, hi)| lo <= idx && idx <= hi)
}

fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_fork_env_keeps_what_the_user_exported() {
        let mut cmd = Command::new("python");
        set_unless_exported(&mut cmd, MACOS_FORK_ENV, |k| k == "PGGSSENCMODE");
        let set: Vec<_> = cmd.get_envs().collect();
        assert_eq!(
            set,
            [(
                std::ffi::OsStr::new("OS_ACTIVITY_MODE"),
                Some(std::ffi::OsStr::new("disable"))
            )]
        );
        assert!(MACOS_FORK_ENV.contains(&("PGGSSENCMODE", "disable")));
    }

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
            super::super::build_mirror(&dir.join("tests"), crate::config::IsolationMode::Copy)
                .unwrap();
        Schema {
            pristine: RwLock::new(Pristine::take(&mirror.root, &mirror.project_root)),
            drifted: AtomicBool::new(false),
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
            assert!(put_back(&schema));
            assert!(!drifted(&schema));
        }
        assert_eq!(schema.restores.load(Ordering::Relaxed), 0);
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
            tests: dir.join("tests"),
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
    fn hanging(
        dir: &std::path::Path,
        no_mutant: &str,
    ) -> (SchemaRunner<PytestRunner>, Arc<Mutant>) {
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
        runner.set_timeout(Duration::from_millis(200));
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
        runner.set_timeout(Duration::from_secs(1));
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
            let ctx = crate::filter::coverage::CoverageContexts::from_json(
                &dir.join("coverage.json"),
                &dir,
                &dir,
            )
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
            runner.first_audited.store(true, Ordering::Relaxed);

            let o = runner.run(&mutant);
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
        let mirror = super::super::build_mirror(&dir.join("tests"), IsolationMode::Copy).unwrap();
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
                mirror.tests.as_os_str(),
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
                mirror.tests.as_os_str(),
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

    /// A kill the no-mutant run clears must happen again with the mutant
    /// still active; one that doesn't (a test broken by another fork
    /// writing into the shared tree, #349) goes to the spawn path.
    #[test]
    fn a_kill_that_does_not_reproduce_goes_to_the_spawn_path() {
        for (again, spawned) in [
            (
                r#"{"status":256,"failed":["t.py::a"],"ran":["t.py::a"]}"#,
                0,
            ),
            (r#"{"status":0,"ran":["t.py::a"]}"#, 1),
            (
                r#"{"status":256,"failed":["t.py::b"],"ran":["t.py::b"]}"#,
                1,
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().canonicalize().unwrap();
            let seen = dir.join("seen");
            let script = format!(
                r#"echo '{{"ready":true}}'
while read req; do
  idof "$req"; reply '{{"pid":0}}'
  case "$req" in
    *'"idx":5'*) if [ -e '{seen}' ]; then reply '{again}'; else touch '{seen}'; reply '{{"status":256,"failed":["t.py::a"],"ran":["t.py::a"]}}'; fi ;;
    *) reply '{{"status":0}}' ;;
  esac
done"#,
                seen = seen.display()
            );
            let mut schema = fake_schema(&dir, &script);
            let mutant = some_mutant();
            schema.index.insert(mutant.id.clone(), 5);
            let runner = fake_runner(&dir);
            assert!(runner.schema.set(Some(schema)).is_ok());
            runner.first_audited.store(true, Ordering::Relaxed);

            let o = runner.run(&mutant);
            assert_eq!(
                runner.spawned.load(Ordering::Relaxed),
                spawned,
                "again={again}"
            );
            if spawned == 0 {
                assert_eq!(o.unwrap().status_label(), "killed");
            } else {
                assert_eq!(
                    lock_recover(&runner.normal).get(&Normal::NotReproduced),
                    Some(&1)
                );
            }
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
    fn recv_names_a_silent_and_an_exited_template() {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let err = recv(&rx, Duration::from_millis(10)).unwrap_err();
        assert!(err.to_string().contains("no answer within"), "{err}");
        tx.send("hi".into()).unwrap();
        assert_eq!(recv(&rx, Duration::from_millis(10)).unwrap(), "hi");
        drop(tx);
        let err = recv(&rx, Duration::from_millis(10)).unwrap_err();
        assert!(err.to_string().contains("exited"), "{err}");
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
}
