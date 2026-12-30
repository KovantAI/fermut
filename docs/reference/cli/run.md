# `fermut run`

Generate mutants, run tests against each, report killed / survived.

```sh
fermut run [PATH]... [flags...]
```

## Flags

### What to run

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `PATH`                      | config `source_root`, else `.`   | Python source root. Give [several](../configuration.md#several-source-roots) to mutate them in one run. |
| `--tests <dir>`             | `<PATH>/tests`                   | Test directory. A file `PATH` looks beside the file; if that `tests/` is missing, the project root's `tests/` is used. Repeat for [several](../configuration.md#several-tests-paths). |
| `--runner pytest\|rstest\|unittest` | `pytest`                 | Pick the Python test runner. `rstest` is a pytest-CLI-compatible drop-in. |
| `--python <PATH>`           | auto-discover                    | Interpreter (path) or virtualenv (dir) to run the tests with (pytest, rstest or unittest) — fermut launches the runner through that interpreter, no PATH reliance. Omitted → auto-discovers an active venv / nearby `.venv`; else pytest/rstest fall back to the bare executable on PATH and unittest to `python3`/`python`. See [Choosing the interpreter](#python-interpreter). |
| `--pytest-arg <ARG>`        | none, repeatable                 | Forward arbitrary args to pytest.                                   |
| `--hypothesis-seed <N>`     | none                             | Pin Hypothesis seed across mutants. Ignored (with a warning) when the test interpreter can't import `hypothesis`, since pytest would reject the flag. See [mutation testing concepts](../../concepts/mutation-testing.md#vocabulary). |
| `--jobs <n>`                | num CPUs                         | Parallel workers (one mutant per worker at a time).                  |
| `--isolation auto\|copy\|hardlink\|reflink` | `auto` | How worker mirrors are populated. See [Isolation](run-isolation.md). |
| `--no-private-home`         | private home on                  | Run tests with your real `HOME`. By default every worker, and every schemata fork, gets a private, empty `HOME` (and `XDG_*` dirs), so tests that create files under `~` can't fail each other across workers (a false kill) or write into your home. Use this when the suite needs real home state: `~/.gitconfig`, credentials, caches under `~`. Such a suite fails the baseline check otherwise, with a hint naming this flag. See [Isolation](run-isolation.md#private-home). |
| `--watch`                   | off                              | Re-run on every `.py` change to sources or tests until Ctrl+C; a newer change cancels a running pass. |

### Which mutants

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `--include <GLOB>`          | all files, repeatable            | Mutate only files matching one of these globs (relative to source root or project root). `--exclude` still applies. Example: `--include 'src/api/**'`. When passed at least once, replaces config `include` (no merge). Needs a fermut release newer than 0.11.0. |
| `--exclude <GLOB>`          | none, repeatable                 | Glob patterns excluding paths from mutation collection (relative to source root or project root). Example: `--exclude 'alembic/**' --exclude 'tests/integration/**'`. When passed at least once, replaces config `exclude` (no merge). |
| `--diff-only [base]`        | off                              | Restrict to lines changed vs base ref (default `main`), uncommitted edits included. Untracked files (not gitignored) count as changed throughout. |
| `--since <SPEC>`            | off                              | Restrict to lines touched since commit or date; untracked files (not gitignored) count as changed throughout. See [Incremental runs](#incremental-runs-since). |
| `--no-diff-only`            | off                              | Override `diff_only`/`since` from config — force full sweep. Mutually exclusive with `--diff-only` and `--since`. |
| `--mutate-migrations`       | off                              | Mutate Django `migrations/0001_*.py` and Alembic `versions/*.py` too. Skipped by default, shown as `migrations` in the summary. Also `mutate_migrations`. |
| `--sample <r>`              | `1.0`                            | Test only this fraction of mutants (0.0–1.0), deterministic.         |
| `--sample-seed <N>`         | `0`                              | Seed for `--sample` selection.                                       |
| `--shard <i/n>`             | off                              | Distributed exec: process only the i-th of n disjoint slices.        |
| `--mutants-from <report>`   | off                              | Leftover wave: test only the mutants a (merged) report left unresolved (`time-budget` skips). See [Leftover waves](#leftover-waves-mutants-from). |
| `--mutant <sel>`            | off                              | Test only the mutants this selects (repeatable): id, def-relative id, glob, substring, or `N` = the N-th outcome in `last.json`. See [Re-running chosen mutants](#rerun-mutants). |
| `--status <status>`         | off                              | Re-run every mutant `last.json` recorded with this status (`survived`, `killed`, `timeout`, `error`, `skipped`, `equivalent`; repeatable). See [Re-running chosen mutants](#rerun-mutants). |
| `--repeat <N>`              | `1`                              | Run the `--mutant`/`--status` selection N times; a mutant whose verdict changes is recorded as `error` and the run exits 1. Doesn't write the cache. |
| `--keep-mirror`             | off                              | Keep fermut's copies of the project that the `--mutant`/`--status` selection ran in, instead of deleting them, and print their paths. See [Re-running chosen mutants](#rerun-mutants). |

### Operators

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `--operators <profile>`     | `minimal`                        | Compare / `and`-`or` operator set: `minimal`, `classic`, `full`. See [Operator profiles](../operators/profiles.md). |
| `--ops <list>`              | all                              | Allowlist operators.                                                  |
| `--skip-ops <list>`         | none                             | Denylist operators (wins over `--ops`).                                |
| `--experimental`            | off                              | Include experimental operators.                                       |
| `--parity`                  | off                              | Include parity operators (cross-tool comparison only — very noisy, never for normal scoring). See [Parity operators](../operators/parity.md). |

### Pre-filters and equivalents

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `--no-ty-filter`            | off                              | Skip the ty pre-filter.                                             |
| `--ruff-filter`             | off                              | Enable the ruff lint pre-filter.                                    |
| `--tce`                     | off                              | Enable the TCE (bytecode-equivalence) pre-filter: drop mutants that `compile()` to a byte-identical code object. Requires `python3` (or `FERMUT_PYTHON`). Also `tce = true`. |
| `--no-equiv-detect`         | detector on                      | Skip the equivalent-mutant detector (AST patterns + CPython bytecode). Survivors are not post-processed; equivalents stay counted. |

### Coverage and test order

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `--coverage [path]`         | flag absent: auto-discover `.coverage`; bare `--coverage`: `coverage.json` | Per-mutant test selection from coverage contexts. Accepts a `.coverage` SQLite DB or a `coverage.json` export (format sniffed). Auto-discovery of `.coverage` at the project root happens only when the flag is absent; a bare `--coverage` with no path means `coverage.json`. See [Coverage](#coverage-integration). |
| `--no-coverage`             | off                              | Override `coverage` from config — disable coverage filtering for this run. Mutually exclusive with `--coverage`. |
| `--select-tests <FILE>`     | off                              | Only use the tests listed in `FILE`. Mutants that only unselected tests cover are skipped as `selection`. The run isn't recorded in history. Needs coverage. See [Test selection](run-test-selection.md#a-subset-of-the-suite-select-tests). |
| `--smart-order`             | off                              | Force smart test ordering on over `smart_order = false` in config. Conflicts with `--no-smart-order`. |
| `--no-smart-order`          | on                               | Disable smart test ordering. On by default, timeout or not — ordering only permutes the selected set, so the score and `--fail-on-regression` gate stay order-invariant. See [Smart test ordering](#smart-test-ordering). |

### Baseline, time and memory limits

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `--no-verify-baseline`      | baseline check on                | Skip the pre-flight check of the unmutated suite. By default fermut runs your full suite once and aborts if it isn't green (a red suite would inflate the score toward 100%). When every mutant is answered from the cache or filtered out, the check doesn't run. Skip only when an earlier step fails on a failing test; `fermut coverage` doesn't ([baseline check in CI](../../guides/ci-quickstart.md#baseline-check-in-ci)). fermut still runs the suite for up to `(--timeout − 5) / factor` seconds (about 8 s at the defaults) to size [timeout budgets](#timeout-budgets); it never fails the run. |
| `--baseline-timeout <SECS>` | `300`                            | Wall-clock cap for the baseline run. Separate from `--timeout` (which bounds a single mutant) because the baseline runs the whole suite. A suite that exceeds it is killed and the run aborts. Raise for large suites. |
| `--baseline-secs <SECS>`    | none                             | Wall time of a green whole-suite run you already did. When fermut's baseline is skipped it sizes `--timeout-factor` timeouts in its place (fermut's own baseline wins when it runs). Used whenever the timeout factor is on (the default); ignored with `--timeout-factor 0` / `--no-timeout-factor`. A whole-suite `pytest --fermut` session passes its session time in `FERMUT_BASELINE_SECS`. |
| `--timeout <s>`             | `30`                             | Per-mutant test timeout.                                            |
| `--timeout-factor <F>`      | `3` (`0` = flat `--timeout`)     | Size each mutant's timeout from the baseline run: `F × baseline wall + 5 s`, capped at an explicit `--timeout`, else at `--baseline-timeout`, so hung mutants stop in seconds. `F` must be at least `2` (or `0`). Needs the baseline; without one, the flat `--timeout` applies. See [Timeout budgets](#timeout-budgets). |
| `--no-timeout-factor`       | off                              | Use the flat `--timeout` for every mutant. Same as `--timeout-factor 0` / `timeout_factor = 0`. |
| `--max-time <SECS>`         | off (whole catalogue)            | Wall-clock ceiling on the testing phase. Evaluates highest-value mutants first (covered before uncovered); once the deadline passes, mutants that would still have run are recorded as `skipped`/`time-budget` (excluded from the score) — in-flight mutants finish; mutants another shard owns or no test covers keep their `shard`/`coverage` skip. A predictable time ceiling for PR gates. See [Time-boxed runs](#time-boxed-runs-max-time). |
| `--gradual`                 | off                              | Build a whole-project result over several `--max-time` runs: untested mutants first, one folder at a time, then the oldest cached verdicts again. Refused with `--no-cache`, `--watch`, `--mutant`/`--status`, `--only-dominators` and `--record-kill-sets`. See [Gradual runs](#gradual-runs-gradual). Needs a release newer than 0.11.0. |
| `--max-memory <SIZE>`       | auto                             | Cap each mutant's memory, e.g. `512M`, `4G`; `0` for off. A mutant past it fails with `MemoryError` and counts as killed. See [Memory cap](#memory-cap). |
| `--no-max-memory`           | off                              | Don't cap mutant memory. Same as `max_memory = "0"`. |

### How tests execute

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `--schemata`                | on where supported               | Require schemata: an unsupported runner or platform is an error instead of a silent normal run. Overrides `schemata = false`. |
| `--no-schemata`             | schemata on                      | Start a fresh pytest per mutant instead of forking one that already imported and collected the suite. Schemata is on by default with the pytest and rstest runners on Unix. See [Schemata](run-schemata.md). |
| `--no-pytest-plugin`        | on                               | Don't load fermut's reporter plugin into per-mutant pytest/rstest runs; infer outcomes from exit codes and output instead. See [Result reporter plugin](#result-reporter-plugin). |

### Cache and history

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `--no-cache`                | cache on                         | Disable the result cache.                                           |
| `--cache-path <p>`          | `<project-root>/.fermut/cache.json`     | Custom cache file location. Project root = nearest ancestor holding `pyproject.toml`, `setup.cfg`, `pytest.ini`, `.pytest.ini`, `tox.ini`, `setup.py` or `.git`; failing that, the nearest ancestor with a `.fermut/` directory. |
| `--cache-scope coverage\|file\|scope` | `coverage`             | Cache-key granularity. `coverage` hashes the code each mutant's covering tests ran (any file) plus all import-time code, so an edit re-runs only the mutants whose tests run it (`file` without coverage). `file` hashes the mutant's whole file. `scope` hashes the enclosing top-level def/class only; it can return stale verdicts when one test indirectly exercises another function. See [Caching](../../concepts/caching.md). |
| `--cache-audit-rate <r>`    | `0.05`                           | Fraction (0–1) of killer-keyed cache hits re-verified against their killing test (at least one when any occur), and a fifth of that share of full hits re-run in full. |
| `--no-cache-audit`          | audit on                         | Skip the cache audits (same as `--cache-audit-rate 0`).             |
| `--no-history`              | history on                       | Skip the run-history log append for this run.                        |
| `--history-path <p>`        | `<project-root>/.fermut/history.jsonl`  | Custom history log location (same anchor as the cache).             |

### Reports

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `--format human\|json`      | `human`                          | stdout output format.                                                |
| `--json <p>`                | none                             | Also write JSON report. A `killed` outcome carries an optional `killer` (the killing test's node id) when pytest coverage selection could name it and, with `--keep-output`, `killer_output` (the tail of that test's failure text). A `timed_out` outcome carries an optional `hung_in` (the test running when the timeout hit; needs the reporter plugin). Every outcome that ran a test carries `duration_ms` (wall time, spawn to exit) and, with the reporter plugin, `test_ms` (time inside tests; `duration_ms - test_ms` is process, import and collection overhead). A cached verdict keeps the timing of the run that produced it. |
| `--junit <p>`               | none                             | Also write JUnit XML.                                                |
| `--html <p>`                | none                             | Also write self-contained HTML report.                                |
| `--markdown <p>`            | none                             | Also write Markdown summary (for PR comments).                        |
| `--stryker <p>`             | none                             | Also write a Stryker [`mutation-testing-elements`](https://github.com/stryker-mutator/mutation-testing-elements) JSON report (schema 2) for its viewers. Embeds the full source of each mutated file. Lists only mutants this run considered: `coverage` skips as `NoCoverage`, `ruff`/`ty`/`tce` rejects as `CompileError`, `time-budget` as `Pending`, equivalent as `Ignored`; scoping skips (`shard`, `sample`, `operator`, …) are left out. Score colour bands: `stryker_thresholds` in [configuration](../configuration.md). |
| `--codequality <p>`         | none                             | Also write a GitLab [Code Quality](https://docs.gitlab.com/ci/testing/code_quality/) JSON report for `artifacts:reports:codequality`: one issue per survived (`major`) or errored (`minor`) mutant, paths relative to the git repository top. The fingerprint hashes the mutant's [`key`](../json.md#mutant), so a survivor inside a `def` or `class` stays the same issue when code above it moves (module-level mutants are keyed by byte offset, so they don't). |
| `--sarif <p>`               | none                             | Also write a [SARIF](https://sarifweb.azurewebsites.net/) 2.1.0 report for [GitHub code scanning](../../guides/github-action.md#code-scanning) and IDE SARIF viewers: one result per survived (`warning`) or errored (`note`) mutant, one rule per operator. Same paths and fingerprints as `--codequality`. Needs a release newer than 0.11.0. |
| `--annotate`                | auto in GHA                      | Emit `::error` / `::warning` annotations for CI.                     |
| `--keep-output`             | off                              | Keep the end of each killing test's failure (`killer_output` on `killed`) and of each errored run's pytest output (`output` on `error`) in the JSON report: the last 15 lines, at most 1,500 characters. Use it to check by hand whether a kill was the mutant's doing or a test failing for its own reasons. Off by default because test output can hold secrets and CI uploads the report. Never stored in the cache: add `--no-cache` to get output for every mutant. Config: `keep_output = true`. |
| `--trend`                   | off                              | Include a compact trend block at the top of the Markdown report.      |
| `--trend-branch <NAME>`     | none                             | Restrict the `--trend` markdown block's "previous run" lookup to entries recorded on this branch. Requires `--trend`. |

### Exit gates

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `--fail-under <SCORE>`      | none (any survivor fails)        | Pass when mutation score is at least `SCORE` (0.0–100.0). Equal to threshold passes. |
| `--fail-on-regression <PTS>`| off                              | Exit non-zero when score dropped more than `PTS` vs the most recent prior entry on the same git branch with the same `config_hash` and fermut version (a config edit or upgrade re-baselines). Requires history. Ignored in `--watch`. |
| `--no-fail`                 | off                              | Never exit non-zero because of the mutation result: write every report and exit 0 even with survivors. For report-only runs (trend shards, dashboard feeds). Replaces the `--fail-under 0` idiom. Mutually exclusive with `--fail-under` and `--fail-on-regression`. Also suppresses the exit for a scoreless / all-errored run, which is still reported as N/A. |

### Kill sets and dominators

| Flag                        | Default                          | Effect                                                              |
|-----------------------------|----------------------------------|---------------------------------------------------------------------|
| `--record-kill-sets <PATH>` | off                              | [experimental] Write each mutant's full kill-set (every covering test that fails) to `PATH` as JSONL, the input to [`subsume`](subsume.md) and [`hom`](hom.md). Drops pytest's `-x`, so it is much slower. Pytest/rstest only. Pair with `--no-cache`: a cache hit runs nothing and records nothing. |
| `--only-dominators`         | off                              | [experimental] Run dominator mutants from `.fermut/dominators.json` and infer the kills they imply; for nightly sweeps, refused with `--diff-only`/`--since`/`--record-kill-sets`. See [`fermut subsume`](subsume.md#fermut-run-only-dominators-experimental). |
| `--audit-inferred <RATE>`   | `0.05`                           | Requires `--only-dominators` (the parser rejects it otherwise). Under `--only-dominators`: fraction of inferred kills re-run against their killing test; any that survives fails the run. |

## Exit codes

Exit code: by default `1` when any mutant survives. With
`--fail-under <SCORE>`, `1` only when the score is below `SCORE`. A scoreless
run (nothing scored) exits `0` unless some mutant errored, then `1`. With
`--fail-on-regression <PTS>`, also `1` when the score dropped more than `PTS`,
and always `1` when combined with `--no-history` (the gate has nothing to read).
Under `--only-dominators`, `1` when any audited inferred kill fails to
reproduce (`.fermut/dominators.json` is stale). `--no-fail` always exits `0`
on the mutation result. A run that errors out (bad config, red baseline, git
failure) exits `3`, even with `--no-fail`; clap usage errors exit `2`. Wire the gate into CI to fail on mutation score.

## Smart test ordering { #smart-test-ordering }

When coverage selects **more than one** test for a mutant, fermut runs
them under pytest's `-x` (stop at the first failure), so the mutant dies
as soon as any selected test fails. Smart ordering runs the **most likely
killer first**, so `-x` short-circuits sooner — cutting per-mutant
wall-clock on hot lines covered by many tests. It picks that order in two
layers:

1. **Cold-start breadth prior.** With no run history, the **most targeted**
   test leads — the one covering the fewest lines *of the mutated file* —
   because a test focused on that file is the likelier killer. Scoping to
   the mutated file (rather than the test's repo-wide footprint) keeps a
   broad integration test that heavily exercises the mutated function ranked
   ahead of a test that merely grazes one of its lines. This needs no
   history: the signal comes from the coverage data already loaded, so it
   helps on the first run and on freshly-changed `--since` lines.
2. **Learned history.** A test that has **historically killed this
   `(file, operator)`** is lifted ahead of the breadth order. History
   dominates once a killer is known; breadth fills the no-history gap.

It's **on by default**, including under a per-mutant timeout (see below),
and self-training: each run records which test killed which
mutant into `.fermut/kill-order.json` (advisory — losing it only costs a
slow run), and later runs read it to order. The win is proportional to
tests-selected-per-mutant; a mutant covered by one test gains nothing.

**Concurrent runs may lose learnings.** The sidecar is rewritten with a
plain load-modify-save at the end of a run, with no file locking. Two
`fermut run` invocations sharing the same `.fermut/` (e.g. parallel shards
in CI, or `--shard`) both read the old file and each overwrites it — the
last writer wins and the other run's newly-learned kills are dropped. This
only forfeits some ordering speedup on the next run, never a verdict. To
keep every shard's learnings, point each at its own `kill_order_path`.

**Ordering never changes the mutation score** — only *which* test pytest
tries first. `-x` exits non-zero iff *some* selected test fails, independent
of order, so a mutant that survives (or is detected) does so either way.

**Ordering stays on under `--timeout`.** With a per-mutant timeout, reaching
the killer sooner can convert a `timed_out` into a `killed` — but both count
as *detected*, and reordering can never produce or remove a `survived`
mutant. So the mutation score and the `--fail-on-regression` gate (score +
survivor ids) are order-invariant with or without a timeout. Killer-first
ordering therefore helps **most** under a timeout, by reaching the kill
before the deadline instead of burning it on slow non-killer tests. (A
`timed_out` outcome is cached, so once cached it is not re-evaluated even if
ordering would now reach the kill in time — the cache, not ordering, decides
that.)

Disable explicitly with `--no-smart-order` (or `smart_order = false` in
config); it then uses the plain coverage order.

The score is order-invariant only when the tests are. A test that asserts on
state an earlier test changed passes or fails depending on what ran before
it, and the learned order changes between runs, so its mutants flip between
killed and survived. Fix such tests, or run with `--no-smart-order`. See
[Framework compatibility](../../guides/frameworks.md#fastapi).

Ordering relies on pytest honoring the node-id order fermut passes on the
command line. A test-shuffling plugin (`pytest-randomly`,
`pytest-random-order`) re-sorts collected tests and silently defeats it —
disable the plugin for fermut runs (e.g. `pytest_args = ["-p",
"no:randomly"]`) if you want the `-x` short-circuit.

The killing test comes from fermut's [result reporter
plugin](#result-reporter-plugin). With `--no-pytest-plugin`, fermut parses
pytest's `FAILED`/`ERROR` summary lines instead, reading them uncolored (it
pipes stdout, so pytest drops color by default). Forcing color on regardless
(`PY_COLORS=1`, `force_color`, or `--color=yes` in `addopts`) wraps those
lines in ANSI escapes, so the killer isn't recorded. That only forfeits the
next run's ordering speedup, never a verdict.

## Result reporter plugin { #result-reporter-plugin }

Every per-mutant pytest (or rstest) run loads a small fermut plugin with
`-p _fermut_reporter`. fermut puts it on the run's `PYTHONPATH` from a
directory beside the worker's mirror, so nothing is installed in your venv
and `PYTEST_DISABLE_PLUGIN_AUTOLOAD` doesn't affect it. The plugin writes
what happened to a per-run JSON-lines file, and fermut reads it:

- **Which test killed the mutant**: the first failed test, used by smart
  ordering and the killer-keyed cache. No stdout capture.
- **Whether the mutant broke an import.** Under coverage-driven node-id
  selection, a mutant that breaks test code's import makes pytest exit 4,
  the same code as a stale node id. The plugin tells them apart: a test
  module that failed to collect, a conftest that failed to import the mutated
  code, or project code raising while pytest configures itself (for example,
  a `filterwarnings` entry naming a warning class in the package under test)
  all count as kills.

The exit code still decides every other verdict. If the plugin produces no
result, for example because it couldn't load, fermut warns once and falls
back to exit codes, a `--collect-only` re-run for exit 4, and output parsing.
`--no-pytest-plugin` (or `pytest_plugin = false`) forces that fallback.

## Timeout budgets (`--timeout-factor`) { #timeout-budgets }

A mutant that sends the code into an infinite loop runs until `--timeout`
(30 s by default). On a suite that takes a second or two, that wait is most
of the run: on more-itertools 85 hung mutants took 63% of all worker time.

By default fermut sizes the timeout from the baseline run instead (`--timeout-factor 3`; `--timeout-factor 0` turns this off). The
baseline runs the whole suite once, and each mutant runs a subset of it, so
an honest run fits in `F × baseline wall + 5 s` (5 s covers interpreter
start-up and running beside the other workers). An explicit `--timeout`
(flag or config) stays the upper limit; the default 30 s does not, and
`--baseline-timeout` caps the budget instead. With a 1.4 s suite and
`F = 3`, mutants get 10 s instead of 30 s; with a 20 s suite, 65 s.

**Slow or hung?** A run that runs out of time is judged by how long its last
test had been running. A hung mutant sits in one test until the deadline; a
run that is only slow (beside other workers, tests starting child Pythons)
began its last test recently. A test stuck for at least half the budget is a
hang: `timed_out`. Otherwise fermut lets the run go on, once, to a total
budget projected from the tests it got through (1.5 × that rate over the
whole selection, at least twice the budget, at most `--timeout` if you set
one, else `--baseline-timeout`), and its verdict stands. The run is not
restarted, so the time it already had counts. A run still slow at the
extended deadline is `error` ("too slow to decide": raise `--timeout` or
lower `--jobs`), unscored. A hang that starts late is caught as a hang at
the extended deadline, so a wrong guess costs time, not the verdict. With
an explicit `--timeout` the budget already reached, there is no room to
extend and the timeout counts as before. pytest and rstest, spawn and
schemata; unittest keeps every timeout as `timed_out`.

- **Verdicts.** A mutant that doesn't hang but makes the suite many times
  slower now counts as timed out (detected) instead of survived. PIT and
  Stryker treat it the same way. Across 6 repos under `--schemata` only 2
  mutants changed this way (more-itertools), while runs with hung mutants
  got 1.2–3.4× faster. Set `--timeout-factor 0` (or `--no-timeout-factor`) to keep the old verdicts.
- **Needs a baseline.** With `--no-verify-baseline` fermut still runs the
  unmutated suite, stopped after `(--timeout − 5) / F` seconds (8.3 s at the
  defaults): the budget is capped at `--timeout`, so a longer suite can't
  tighten it anyway. A suite that finishes green in time sizes the budget
  (and the default `--max-memory` cap); one that runs longer, or fails, leaves
  every mutant on the flat `--timeout` and never fails the run. `--baseline-secs SECS`
  skips that run and gives the wall time of a green whole-suite run
  you already did. [`pytest --fermut`](../../guides/pytest-plugin.md) does
  this on a whole-suite session: it passes its own session time (the summed
  test time under pytest-xdist, since a mutant runs serially) in
  `FERMUT_BASELINE_SECS`.
- **Busy machines.** The baseline runs alone; mutants run beside
  `--jobs` other workers. On an oversubscribed runner a mutant that runs
  most of the suite can take several times the baseline. Such a run gets
  more time (above); if "too slow to decide" errors climb,
  raise `--timeout` or lower `--jobs`.
- **`fermut run` only.** `autofix` and `hom` re-run mutants with the flat
  `--timeout`.
- **History and cache.** The factor is part of the run's configuration, so
  `fermut trend` shows the switch to the default as a config change, and
  verdicts cached by flat-timeout runs are re-run once. The computed budget
  is not: it moves a little with each baseline and would otherwise invalidate
  the cache on every run.

Set it in config as `timeout_factor` under `[tool.fermut]`.

## Memory cap (`--max-memory`) { #memory-cap }

A mutant that turns a loop into an endless append grows until its timeout:
single processes reached 4–8 GB, and with several workers a whole run
10–18 GB, enough to swap or get a CI runner killed. fermut caps each
mutant's memory on Linux, macOS and Windows. Past the cap the mutant's run
fails (`MemoryError` on Linux and Windows, a kill on macOS) and the mutant
counts as killed — usually long before its timeout.

- **Default.** 4 × the baseline run's peak memory, at least 2 GiB, so a clean
  mutant has the room the clean suite had and more. Without a green run of
  fermut's own (`--no-verify-baseline` with a suite longer than the timeout
  probe, see [timeout budgets](#timeout-budgets)) there is nothing to size
  from and mutants run uncapped unless you pass `--max-memory`.
- **Verdicts.** The default cap only ends runaway mutants sooner (killed
  instead of timed out, both detected). An explicit `--max-memory` is part of
  the cache and history scope, since a cap below what the suite needs would
  turn survivors into kills.
- **Platforms.** On Linux the kernel enforces it. macOS ignores that limit,
  so fermut samples each mutant's test process every 50 ms and kills it past
  the cap (also scored killed); a fast-growing mutant can overshoot by one
  sample, and memory in xdist workers or the test's own subprocesses isn't
  counted. On Windows each mutant's run joins a Job Object that caps every
  process in it, the test's own subprocesses included, at that much committed
  memory; the baseline's job measures its peak for the default. If Windows
  refuses the job (fermut itself runs in a job that forbids nesting), fermut
  warns once and runs uncapped.
- **Schemata.** On Linux a forked mutant inherits the
  [schemata](run-schemata.md) template's memory, and the cap counts it, so the
  mutant's tests get only what is left. fermut logs the split and warns under
  1 GiB left: see [Schemata memory](run-schemata.md#memory).

- **Sizing `--jobs`.** The cap is per mutant, and `--jobs` (default: the
  number of CPUs) mutants run at once, so a bad moment can take up to
  `--jobs` × the cap, plus one copy of your loaded suite under
  [schemata](run-schemata.md#memory). Keep that under the machine's RAM:
  on a 16 GB laptop with 8 CPUs and a 2 GiB cap, lower `--jobs` to 6 or
  pass `--max-memory 1G` (if the suite fits in it).

Set it in config as `max_memory` under `[tool.fermut]`.

## Schemata { #schemata }

With the pytest or rstest runner on Unix, mutants run in forks of one pytest that
already imported and collected the suite, instead of a fresh pytest each:
1.5–3.9× faster on most suites tested, with the same verdicts. What runs
the normal way instead, how kills are confirmed, and how to turn it off:
**[Schemata](run-schemata.md)**.

## Time-boxed runs (`--max-time`) { #time-boxed-runs-max-time }

`--max-time <SECS>` caps the **testing phase** at a wall-clock ceiling —
a time budget instead of a mutant budget. For a PR gate a time ceiling
is more predictable than `--sample`: it bounds how long the job runs
regardless of how the mutant count grows.

How it works:

- Mutants are ordered **highest-value first** — mutants a coverage-selected
  test can actually reach sort ahead of uncovered ones (which the coverage
  filter would skip anyway). Parallel workers mean this biases *start* order
  rather than strictly serializing, but since uncovered mutants are cheap
  coverage-skips the expensive budget still lands on covered mutants — so the
  mutants left untested at the deadline are the least informative.
- Once the deadline passes, every mutant **not yet started** that would have
  run is recorded as `skipped` with filter `time-budget`. Mutants another
  shard owns or no test covers keep their `shard` / `coverage` skip, so the
  "not tested" count and `merge`'s never-tested count cover only real work
  left undone. A mutant with a [cached verdict](../../concepts/caching.md)
  that still holds is reported with it, budget or not, so repeated time-boxed
  runs add up. Mutants already **in flight finish** — the ceiling is soft by
  one slowest-mutant.
- Budget-skipped mutants are **excluded from the score denominator** (like a
  coverage or shard skip), so the reported score is over the mutants that
  ran or had a cached verdict. The count surfaces in the summary line
  (`skipped: N (time-budget N)`) and as a `WARN` log, so a truncated run never
  looks like a clean full sweep. A run where the budget expired before *any*
  mutant ran scores **N/A**, not a vacuous 100%.
- A run the budget cut short is recorded as **partial** in history and
  never compared for a regression: `--fail-on-regression` prints
  "skipped: this run hit the --max-time budget" and doesn't gate. Gate a
  time-boxed run on `--fail-under` instead.

The budget covers the testing phase only. Baseline verification, mutant
generation, and the `ty` pre-filter are separate fixed costs it does not
bound — the same floor `--sample` has. Pair with `--no-verify-baseline` in
CI, if an earlier step there fails on a failing test, to keep the whole job under budget, and
pass that run's time as `--baseline-secs`: without a baseline, the
[timeout budget](#timeout-budgets) falls back to the flat `--timeout`.

Set it in config as `max_time` under `[tool.fermut]`.

## Gradual runs (`--gradual`) { #gradual-runs-gradual }

For a project too big to mutate in one go. Repeat one command, nightly say,
with the `.fermut/` directory kept between runs:

```sh
fermut run src --gradual --max-time 1800 --no-fail
fermut cache stats src    # the score so far, and how much is pending
fermut cache report src   # the same as a full report, survivors listed
```

- Untested mutants run in path order, so one folder is finished before the
  next is started. A mutant whose code or tests changed counts as untested.
- Cached verdicts that still hold are reported without running.
- When nothing is untested, the time left re-runs the oldest cached verdicts.
  A confirmed verdict is dated now, so the next run moves on to others; a
  changed one replaces it, with a warning. This catches verdicts gone stale in
  ways the [cache key](../../concepts/caching.md) can't see, such as a flaky
  test.

Without `--max-time` every untested mutant runs and nothing is re-run. With
it, the baseline check runs even when everything is cached, because cached
verdicts may be re-run. For CI, see
[Nightly gradual run](../../guides/shared-cache.md#nightly-gradual-run).

## Leftover waves (`--mutants-from`) { #leftover-waves-mutants-from }

A sharded sweep whose shards use `--max-time` (to stay under the CI job
limit) can leave mutants `skipped/time-budget` on a slow runner. They are
left out of the merged score, so that sweep scores fewer mutants than a
complete one. Run them in a second wave:

```sh
fermut merge shard-*.json --json merged.json            # warns: N never tested
fermut run --mutants-from merged.json --json wave2.json  # only those N
fermut merge merged.json wave2.json --require-complete --history entry.json
```

`--mutants-from` tests only the mutants the report left unresolved; every
other mutant is a `shard` placeholder in its report, so merge fills the
gaps from it. It combines with `--shard i/n` to split a large wave across
jobs. It doesn't change the `config_hash` merge checks, so the wave merges
with the shards' reports.

## Re-running chosen mutants (`--mutant`, `--status`) { #rerun-mutants }

"I wrote a test: did it kill that mutant?" Re-run just that mutant:

```sh
fermut run --mutant 'src/m.py::scale@12:arith-op-swap:*->+'  # a key from show/explain/next
fermut run --mutant 'src/m.py::scale@*'                      # a glob over keys
fermut run --mutant 3                                    # the 3rd outcome in last.json
fermut run --status survived                             # every survivor of the last run
```

A selector matches the mutants generated this run, so it works on a fresh
checkout. It is an exact key (`src/m.py::scale@12:arith-op-swap:*->+`,
printed by `show`, `explain` and `next`; it survives edits elsewhere in the
file) or id, each absolute or relative to the project root, a glob (`*`,
`?`, `[...]`) over either, else a substring of either or of the printed row. A selector that matches
nothing is an error listing the closest keys. `--mutant` and `--status`
combine (union). `--status` matches by key, so an edit elsewhere in the file keeps its
mutants selected; one whose own function changed no longer exists, and
fermut counts those and carries on.

What changes in a selected run:

- Every other mutant is `skipped` (filter `unselected`). The other filters
  still apply, so a selected mutant ty or coverage rejects shows why.
- The selected mutants always run: no cache lookup. Their verdicts are still
  written to the cache. For the cached path, run `fermut run <file>`.
- No history is recorded, and `--trend`/`--fail-on-regression` are refused
  (as are `--watch`, `--shard`, `--mutants-from`, `--sample`,
  `--record-kill-sets` and `--only-dominators`).
- `.fermut/last.json` keeps the rest of the last run: each re-run mutant's
  verdict replaces the old one. When the last report scored a different
  universe (other ops, profile or scope), or there is none, it holds only
  the re-run mutants and fermut says so.
- `--json`, `--junit`, `--html`, `--markdown`, `--stryker`, `--codequality` and
  `--sarif` get this run's report: the selection only.
- The human output lists each selected mutant with its verdict, and the
  previous one when it changed: `… [arith-op-swap] `*` → `+`  survived → killed`.
- With coverage, the baseline runs only the tests that cover the selected
  mutants, not the whole suite: a red test elsewhere doesn't stop the run.
  A kill by a red selected test is still caught: every kill is re-run with
  no mutant and scored `error` if the tests fail anyway. Without coverage,
  or when a selected mutant has no covering test, the whole suite runs.

`--repeat N` runs the selection N times and prints a tally per mutant
(`killed 9/10, survived 1/10  ← flaky`). A mutant keeps its verdict only
when all N runs agree; otherwise it is recorded as `error`
(`verdict flipped across 10 runs: killed 9, survived 1`) and the run exits
1, so a repro script can loop on it.

To check a kill by hand, the run logs each selected mutant's test command:
the arguments, working directory, and the environment fermut sets on top
of yours (`PYTHONPATH`, `PYTHONHASHSEED`, the private `HOME`, …; a leading
`-` marks a variable it removes). Under schemata it logs the template's
command once, then the tests each fork ran and its `FM_ACTIVE` index.
`--keep-mirror` leaves the copies of the project on disk and prints their
paths (`kept mirror: …`): each holds the project in `project/`, the private
home in `h/` and pytest's temp root in `t/`. The mutant's patch is already
reverted, and files a test changed are restored; the copy is the tree the
tests ran in. Every copy the run made is kept: the baseline's, one per
worker, and the schemata template's (which holds the schematized sources).
Delete them when done.

## CLI overrides vs config

CLI flags override the loaded config. Precedence is **CLI > config-file >
built-in defaults**. The common pattern: keep `fermut.toml` tuned to your
primary profile (usually `pr-gate`), then have other CI jobs override
individual knobs from YAML:

```yaml
# Same fermut.toml as the PR gate, broadened to a nightly sweep.
- run: |
    fermut run src/ \
        --tests tests/ \
        --experimental \
        --ops "" \
        --timeout 60 \
        --markdown nightly.md
```

Each list (`ops`, `skip_ops`) merges independently — a CLI `--ops`
overrides the file's `ops` but leaves the file's `skip_ops` intact.

## Coverage integration { #coverage-integration }

With per-test coverage (a `.coverage` auto-discovered at the project root,
or `--coverage <path>`), fermut skips mutants on lines no test executes and
runs each remaining mutant against only the tests that executed its line.
Details, precedence and the freshness guard:
**[Test selection](run-test-selection.md)**.

## Selecting tests (`--select-tests`) { #select-tests }

`--select-tests FILE` restricts the run to the tests listed in `FILE`;
tests pytest deselects (`-k`, `-m`, `--deselect`) narrow it the same way.
See **[Test selection](run-test-selection.md#a-subset-of-the-suite-select-tests)**.

## Incremental runs (`--since`)

`--diff-only main` is branch-relative. fermut resolves `git merge-base main
HEAD`, then diffs that commit against the **working tree** (`git diff
<merge-base>`), so the line set is the branch's committed changes **plus
uncommitted edits**. Changes that landed on `main` after the branch point are
not included. Right tool for PR-time gates. When `main` isn't a local ref
but `origin/main` is (CI PR checkouts), fermut uses `origin/main`. If the merge base can't be
resolved (a shallow clone, unrelated histories), fermut exits with an error
instead of running zero mutants. Fetch full history (`fetch-depth: 0`) or
pass `--no-diff-only`.

For "what's changed since I last ran fermut?", "only test the last
week", or "run against a specific tag", use `--since`:

```sh
fermut run pkg/ --since v1.2.0
fermut run pkg/ --since HEAD~10
fermut run pkg/ --since abc123
fermut run pkg/ --since 2025-12-01
fermut run pkg/ --since '1 week ago'
```

`SPEC` is resolved in two steps:

1. **Git ref** — `git rev-parse --verify <SPEC>^{commit}`. Resolves
   SHAs, branches, tags, `HEAD~N`, reflog notation.
2. **Date** — if rev-parse fails, fall back to
   `git log -1 --before=<SPEC> --format=%H HEAD`. Anything `git log
   --before` accepts: ISO dates, `'yesterday'`, `'1 week ago'`.

Then `git diff --unified=0 --relative <commit>` produces the line set.
This diff **includes uncommitted working-tree changes** — editing a file
locally re-runs its mutants without needing to commit.

`--diff-only` and `--since` are mutually exclusive on the command line.
A CLI scope replaces the config's: `--since HEAD` works on a config that
sets `diff_only = "main"`, and `--diff-only` overrides a config `since`.
Setting both keys in the config is an error.

## Choosing the interpreter { #python-interpreter }

The pytest runner needs a Python interpreter that has `pytest` installed.
With no `--python` and no venv found, fermut spawns a bare `pytest` resolved from `PATH` — which
breaks in environments that won't let you put a venv's `bin/` on `PATH`
(locked-down agent sandboxes, some CI), and is ambiguous when several
interpreters are around.

`--python` removes the ambiguity. Give it either an **interpreter path**
(`--python /opt/py/bin/python3.12`) or a **virtualenv directory**
(`--python .venv` — fermut maps it to the interpreter inside). fermut then
runs `<python> -m pytest`, so the run uses *that* interpreter's pytest and
its venv's packages, with no dependence on `PATH`.

When `--python` is omitted, fermut auto-discovers an interpreter likely to
have pytest, in order:

1. the active virtualenv (`$VIRTUAL_ENV`);
2. a `.venv` found walking up from the source root (stopping at the repo
   root);
3. otherwise `None` — fall back to a bare `pytest` on `PATH` (the historical
   behavior).

Only venvs are auto-discovered: a bare system `python3` may lack pytest, so
fermut leaves that case to the PATH fallback. Set it in `fermut.toml` with
`python = ".venv"` (relative values resolve against the config's directory).
The interpreter is part of the cache key and the history config hash, so
switching interpreters never reuses another's cached verdicts or marks the
runs as directly comparable.

`--python` applies to every runner. `pytest` runs `<python> -m pytest` and
`unittest` runs `<python> -m unittest`. `rstest` is a native binary with no
Python module, so fermut runs the `rstest` beside the interpreter (the venv's
`bin/`), falling back to `rstest` on `PATH`.
With no venv found, `unittest` falls back to the `python3` (or `python`) on
`PATH`.

## Isolation modes { #isolation-modes }

Each worker runs mutants in its own mirror of the project, so a patched
file never touches your source, and tests run with a private `HOME`.
`--isolation auto|copy|reflink|hardlink` picks how mirrors are built
(`auto` by default). See **[Isolation](run-isolation.md)**.
