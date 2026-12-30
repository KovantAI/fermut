# Troubleshooting

The symptoms we see most often. Start with `fermut doctor --strict`
— it catches most of these automatically.

- **[Errored outcomes](errored-outcomes.md)** — many mutants come
  back `error`. Usually an order-dependent or flaky test, or coverage
  naming tests pytest no longer collects.
- **[Timeouts](timeouts.md)** — many mutants `timed_out`. Loop
  mutants or slow fixtures.
- **[Phantom survivors](phantom-survivors.md)** — survivor doesn't
  reproduce by hand.
- **[Score swings](score-swings.md)** — same commit, different
  scores between runs.
- **[Coverage rejected](coverage-rejected.md)** — the coverage
  database (`.coverage` or `coverage.json`) lacks per-test contexts.
- **[ty not found](ty-not-found.md)** — ty pre-filter warning.
- **[PR comment fails](pr-comment-fails.md)** — `gh: command not
  found` in CI.
- **[Diff-only finds nothing](diff-only-empty.md)** — empty mutant
  set despite local edits.
- **[Permission denied writing `.fermut/`](permission-denied.md)**
  — sandbox / volume ownership.
- **[Missing expected mutants](missing-mutants.md)** — a filter
  dropped them.

## First-run surprises { #first-run }

In roughly the order people hit them:

- **Lots of `error` outcomes.** Usually an order-dependent test (it
  needs an earlier test's setup, so it fails when a mutant runs only a few
  tests), or coverage naming tests pytest no longer collects. `fermut show
  <id>` prints the reason. See
  [errored outcomes](errored-outcomes.md).
- **Score wobbles between identical runs.** Hypothesis seed isn't
  pinned, or you have order-dependent tests. Pin
  `hypothesis_seed` in `fermut.toml`; for flaky tests see
  [Flaky tests](errored-outcomes.md#flaky-tests).
  See [score swings](score-swings.md).
- **`--diff-only` fails with a git error.** Shallow clone (`git
  clone --depth 1`, or CI checkout with `fetch-depth: 1`) means
  the base or merge-base isn't reachable. Fetch full history. Zero
  mutants with no error usually means you're on the base branch. See
  [diff-only empty](diff-only-empty.md).
- **Lots of timeouts.** Some tests don't terminate cleanly under
  arithmetic mutants (infinite loops on boundary-shifted
  conditions). Those already count as detected. If slow but correct
  tests time out, raise `--timeout-factor` (the limit is
  `3 × baseline + 5 s`, capped at `--timeout` when you set one), or that
  `--timeout`.
- **Score lower than expected.** Not a bug. Even mature libraries
  score 67–86% ([benchmarks](../benchmarks.md#cold-runs-pinned-oss-repos)).
- **Run is much slower than the
  [benchmark times](../benchmarks.md#cold-runs-pinned-oss-repos).** Check that
  the ty filter isn't disabled (`ty_filter = false` / `--no-ty-filter`),
  and that coverage is being honored (the `.coverage` DB has per-test contexts).
- **`pytest` fails to collect before fermut even starts.** A previous
  mutation tool may have left a top-level `mutants/` (mutmut) or
  similar directory containing duplicate test-module basenames. The
  duplicates trigger collection errors like *"No module named
  'foo.bar_test'"* across dozens of files. Add the legacy directory
  to `--ignore=` (e.g. `pytest --ignore=mutants`) or delete it before
  generating coverage. `fermut doctor` flags this under
  `legacy-artifacts` when it detects the dir.
- **`baseline suite exceeded --baseline-timeout (300s)`.** Before
  mutating anything, fermut runs your whole suite once, and stops it after
  5 minutes. For a longer suite, raise it: `--baseline-timeout 900`, or
  `baseline_timeout = 900` in `fermut.toml`.
- **Score is 100% with thousands of `skipped` and no tests actually
  running.** Coverage was produced with `coverage run
  --context=test` (a static label, not per-test contexts) or with
  `dynamic_context = test_function` (dotted Python names, not pytest
  nodeIDs). Regenerate with `COVERAGE_CORE=ctrace pytest --cov=src --cov-context=test`.
  See [Coverage](../../guides/coverage.md#generate-coverage-with-per-test-contexts).

## By error message

Search this page for the start of the message fermut printed.

| Message starts with | What it means | Fix |
|---|---|---|
| `baseline test suite is not green — aborting before mutation` | The unmutated suite fails under fermut, which would make every mutant look killed. | Get `pytest` green first. If it passes when you run it yourself, the suite probably needs your real home directory: pass `--no-private-home` ([Isolation](../cli/run-isolation.md#private-home)). Otherwise fermut's copy of the project broke it: please report it. |
| `baseline suite exceeded --baseline-timeout (300s)` | The whole-suite baseline run took longer than `--baseline-timeout` (default 300 s), so fermut stopped it before testing any mutant. | Raise it: `--baseline-timeout 900` or `baseline_timeout = 900`. If the suite normally finishes in time, a test is hanging: the message ends with the run's last lines. |
| `could not start the test runner: … was not found on PATH` | fermut found no project Python (`--python`, an active `$VIRTUAL_ENV`, or a nearby `.venv`) and no `pytest` on `PATH`. | Pass `--python /path/to/venv`, or activate the venv. See [Choosing the interpreter](../cli/run.md#python-interpreter). |
| `no tests collected: unittest discover … found 0 tests` | The `unittest` runner is configured, but the tests are pytest-style functions. | Set `runner = "pytest"` in `fermut.toml`. |
| `environment not ready — run fermut doctor` | `fermut baseline` runs `doctor` first, and a check failed. | Run [`fermut doctor`](../cli/doctor.md) and fix each `[fail]`. |
| `coverage file … has no per-test contexts` | The coverage data says which lines ran, not which tests ran them. | [Coverage rejected](coverage-rejected.md). |
| `coverage file … has per-test contexts, but all … fall outside project_root` | The tests live outside the project root: the nearest directory above the source root with a project marker (`pyproject.toml`, `setup.cfg`, a pytest/tox config, `setup.py`, or `.git`). | Run against a root that contains both the code and its tests, such as the monorepo root (see [Projects](../../concepts/projects.md)). |
| `coverage file keys do not resolve under source_root or any ancestor` | The coverage was recorded in another directory or checkout, so its paths don't match yours: every mutant looks uncovered. | Rebuild it from the project root: `fermut coverage`. |
| `ignoring auto-discovered coverage … it is older than` | A source or test file changed after `.coverage` was written and fermut couldn't refresh it (no `fermut coverage` sidecar, or the refresh failed), so the run proceeds without coverage: much slower, and uncovered lines count as survivors. | Generate it with `fermut coverage`, which `fermut run` then keeps fresh ([freshness guard](../../guides/coverage.md#freshness-guard)). |
| `coverage … looks stale` | Same, for a file passed with `--coverage`, or a config `coverage` other than the project root's `.coverage`: fermut uses it anyway. | Run `fermut coverage`. |
| `` `ty` not found in the project venv or on PATH `` | The embedded type checker is off or unavailable, and there's no `ty` binary. | [ty not found](ty-not-found.md). |
| `` `--schemata` needs fork() `` | Schemata was required on a platform without `fork` (Windows). | Drop `--schemata` / `schemata = true`; mutants run the normal way. For schemata speed on Windows, run fermut inside WSL2 ([Windows support](../policies/windows.md)). |
| `--schemata: the template couldn't start, running every mutant normally` | The [schemata](../cli/run-schemata.md) template, a pytest session, stopped before its test loop. Verdicts are still right, only slower. | Read the stderr tail in the warning (a usage error or conftest import failure) and run that pytest command yourself. See [When the template won't start or dies](../cli/run-schemata.md#template-failures). |
| `--schemata: the template stopped answering, running the remaining mutants normally` | The schemata template died mid-run. `SIGKILL` with no traceback usually means out of memory. | Lower `--jobs` or set a smaller `--max-memory`. See [When the template won't start or dies](../cli/run-schemata.md#template-failures). |
| `--schemata: tests changed files inside the project tree and didn't put them back` | A test changed files in the project under a mutant. fermut puts them back up to three times, then runs the rest normally. | Have the test write under `tmp_path`. See [Files tests leave behind](../cli/run-schemata.md#files-left-behind). |
| `--schemata: the template holds … MiB` | On Linux, each fork's `--max-memory` cap counts the schemata template's memory, and under 1 GiB is left for the mutant's tests. Tests that allocate can fail with `MemoryError` in a fork. | Raise `--max-memory`. See [Schemata memory](../cli/run-schemata.md#memory). |
| `config sets both diff_only and since; they are mutually exclusive` | Both keys are in the config. | Keep one. On the command line, `--diff-only <ref>` overrides a configured `diff_only`. |
| `missing shard report(s)` | `fermut merge` got fewer shard reports than the run had shards. | Pass every shard's report; see [Sharded full sweep](../../guides/integrations.md#sharded-full-sweep). |
| `--pr not given and could not infer from $PR_NUMBER or $GITHUB_REF` | `fermut pr-comment` ran outside a pull-request job. | [PR comment fails](pr-comment-fails.md). |
| `unknown operator: …` | A name in `--ops` / `--skip-ops` / `ops` isn't an operator, or a `custom:` name isn't in `custom_ops`. | Check the spelling against [Operators](../operators/index.md) or your config. |
| `no mutant matches …` | `fermut explain` was given an id or index from a different report. | Use an id from the same report, e.g. from `fermut next`. |
| `noisy operators (survivors ≥ kills): …` | Not an error: these operators produced at least as many survivors as kills in this run. | Consider `skip_ops` for them, after checking their survivors aren't real gaps. |

## See also

- **[`fermut doctor`](../cli/doctor.md)** — the
  auto-checker.
- **[Getting help](../../getting-started/getting-help.md)** — how
  to open a productive issue.
