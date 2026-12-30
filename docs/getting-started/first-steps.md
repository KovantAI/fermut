# First steps

Five minutes from zero to a mutation report. Assumes fermut is installed
— see **[Installation](installation.md)** if not.

If you've never used mutation testing before, the short pitch: line and
branch coverage tells you which lines tests *execute*; mutation testing
tells you which lines tests *check*. fermut mutates the source, re-runs
your tests, and reports which mutations survived — those are the gaps
your tests don't actually catch.

This page walks the **solo loop**: one developer, one machine, no CI.
That's the fastest path to seeing whether fermut earns its keep on your
codebase. Once you're convinced, **[Rolling out to a team](../guides/projects.md)**
covers the team rollout (baseline → measure-only CI → gate → tighten).

The whole loop at a glance; each step is explained below:

```sh
fermut init                      # write fermut.toml
fermut baseline                  # check the env, build .coverage, sample a score
fermut run src/ --tests tests/   # full mutation report
fermut show                      # list survivors; `fermut show 3` prints one as a diff
# ...write a test that fails on that diff, then:
fermut coverage                  # refresh per-test coverage: tests changed
fermut run src/ --tests tests/   # re-run; cached verdicts are reused
```

Skip `fermut coverage` after editing tests and the re-run can still select
tests from the old coverage, so the new test may not run against the
mutant it kills.

## 1. Initialize the project

`fermut init` walks up from the current directory to find the project root
(nearest ancestor with `pyproject.toml`, `setup.cfg`, a pytest/tox config,
`setup.py`, or `.git`; see [Projects](../concepts/projects.md)), detects the
source/tests layout, checks which test runner is on `PATH`, and writes a
config tuned to the repo.

```sh
cd path/to/your/project
fermut init
```

Output:

```
fermut init — detected:
  project root : /work/project
  source root  : src
  tests        : tests
  runner       : pytest
  ty filter    : on
  coverage     : wired (coverage detected in project)
  pkg manager  : Uv
  python files : 142 (Medium)
  profile      : auto (size-based: Medium)

wrote /work/project/fermut.toml
```

`coverage: wired` means `init` wrote `coverage = ".coverage"` into the
config (it detected `pytest-cov` / a coverage setup) — the `.coverage`
database itself is produced by the next step. If no coverage dependency were found you'd see
`coverage: off (no coverage dependency found)` here and `init` would skip
the key (and `fermut doctor` would surface a `[fail]` for the missing
`pytest-cov`).

`init` is non-interactive and idempotent. Re-run with `--force` to
overwrite, `--dry-run` to preview without touching disk.

fermut keeps its files in `.fermut/` and coverage data in `.coverage`. Add
them to `.gitignore`, except the two worth committing, the score history and
the [mutant ledger](../reference/cli/ledger.md):

```gitignore
.coverage
.coverage.fermut-fingerprints.json
.fermut/*
!.fermut/history.jsonl
!.fermut/ledger.toml
```

For the solo loop, the auto-detected defaults are fine. Profile choice
(`pr-gate`, `nightly`, `local`, `library`) matters once you're wiring CI
— covered in **[Rolling out to a team](../guides/projects.md#step-2-pick-a-profile)**.

## 2. Get an honest baseline

The quickest answer to "where do I stand" is one command:

```sh
fermut baseline
```

It runs [`fermut doctor`](../reference/cli/doctor.md), builds per-test
coverage, and runs a sampled mutation pass over covered code. Then it
prints line coverage next to the mutation score, a grade, and the files
with the most survivors:

```text
  line coverage     92%
  mutation score    61%  (on covered code, 10% sample)
  ───────────────────────────────
  test-quality gap  39 pts   ← covered code whose behavior no test checks
  untested risk     8%     ← lines no test executes at all

  grade: Ok — real gaps in covered code
```

The gap between the two numbers is the point: covered lines whose
behavior no test checks. The run is logged as run zero in the
[trend](#5-watch-the-trend). `--full` gives the exact score instead of
the 10% sample. On a small project, where the sample scores fewer than 30
mutants, `baseline` tests every covered mutant by itself. See
[`fermut baseline`](../reference/cli/baseline.md).

`baseline` ends by suggesting `fermut next`, but it writes no per-survivor
report. `fermut next` and `fermut show` need a full `fermut run` first; the
rest of this section does that.

Generate per-test coverage first. fermut uses it to run only the tests
whose execution touched the mutated line — biggest wall-clock win on any
non-trivial suite.

You'll need `coverage` and `pytest-cov` installed (see
**[Installation prerequisites](installation.md#prerequisites)** if you
skipped it). Quick sanity check: `coverage --version`.

Generate per-test coverage:

```sh
fermut coverage
```

This writes coverage.py's `.coverage` database, which `fermut run` finds at
the project root by itself. Run it again after you add tests: it refreshes
incrementally.

It runs pytest with `--cov-context=test`, which is what tags each covered line with the pytest
nodeID of the test that touched it. Without it, fermut knows the line
is covered but not by *which* test, so it falls back to running every
test against every mutant. See
**[Coverage](../guides/coverage.md)** for the full setup (and the
one common footgun if your coverage ends up with a single static label
instead of per-test contexts).

Then baseline. No `--diff-only`, no CI — just an absolute number to
anchor everything else.

```sh
fermut run src/ --tests tests/ --json baseline.json
```

`fermut run` streams progress logs (the `INFO fermut::…` lines) to
**stderr**; the report goes to **stdout**. That's why piping to a file or
adding `-q` (quiet) gives just the clean report — the sample outputs shown
below are the `-q` form. The `INFO` lines aren't errors.

**How long should this take?** Mostly as long as your suite takes,
times the number of mutants that reach it. Cold runs with default
settings, coverage included, on one machine
([benchmarks](../reference/benchmarks.md#cold-runs-pinned-oss-repos)):

| Library        | Mutants generated → tested | Cold run |
|----------------|----------------------------|----------|
| markupsafe     | 1,069 → 217                | ~15 s    |
| pyjwt          | 6,475 → 1,730              | ~53 s    |
| more-itertools | 9,451 → 3,326              | ~2 min   |
| typer          | 6,414 → 1,597              | ~3.5 min |
| werkzeug       | 41,146 → 7,982             | ~3 min   |

typer has fewer mutants than werkzeug but a much slower suite, which is
why it takes longer. If your run is dramatically slower than this on first pass, the
usual suspect is the coverage filter not being applied (no per-test
contexts — see [coverage-rejected](../reference/troubleshooting/coverage-rejected.md)).
ty runs in-process by default, so the `ty` binary isn't needed for a
normal run. If the embedded checker is unavailable and the binary is
missing too, the run aborts before any mutant is tested; see
[ty-not-found](../reference/troubleshooting/ty-not-found.md).
Re-runs reuse cached verdicts: a re-run with nothing changed tests no
mutants and skips the baseline suite run (pyjwt: ~38 s cold, ~0.3 s
warm, [measured together](../reference/benchmarks.md#warm-and-loop-runs-the-incremental-story)). After an edit, run `fermut coverage` first; see
[Coverage → Freshness guard](../guides/coverage.md#freshness-guard).

> **Coverage generation failed?** Fix it before continuing — fermut
> treats `coverage` + `pytest-cov` as required and `fermut doctor`
> reports them under `[fail]`, not `[warn]`. The most common causes
> are a forgotten venv activation (so `pytest-cov` isn't importable
> from the `python3` on `PATH`), or stale legacy mutation artifacts
> like `mutants/` breaking pytest collection (pass `--ignore=mutants`).
> See **[Coverage](../guides/coverage.md)** for runner-specific setup.

Output — a line per survivor/timeout/error, then a one-line summary:

```
SURVIVED  src/auth.py:42@1187 [boundary-shift] `>=` → `>`
TIMEOUT   src/slow.py:88@2306 [arith-op-swap] `*` → `/`

152 mutants — killed: 140, survived: 8, timeout: 1, skipped: 3 (coverage 3), equivalent: 0, errored: 0  | score: 94.6%
```

The `skipped` count breaks down by the filter that dropped each mutant
(`operator`, `parity`, `experimental`, `coverage`, `ty`, …) so a large
total reads as deliberate filtering, not mutants silently going untested.

`detected = killed + timeout`; skipped and equivalent mutants are excluded
from both sides of the ratio (here `141 / 149 = 94.6%`). See
**[mutation score](../concepts/mutation-testing.md#the-mutation-score)**
for the formula.

Don't panic at the first score. Nine mature, well-tested open-source
libraries score **67–86%** with fermut's defaults
([benchmarks](../reference/benchmarks.md#cold-runs-pinned-oss-repos)), and
a suite that has never been mutation-tested usually starts lower. The
gap is the distance between "tests exist" and "tests would catch a
regression," not a tooling failure. The
number to watch is the trend, not the absolute floor. Save
`baseline.json` — it's the "before" snapshot.

Exit code is non-zero when any mutant survives, which is how `fermut run`
slots into CI as a gate later. For now, ignore it.

### What can go wrong on the first run

The most common surprises, in roughly the order people hit them:

- **Lots of `error` outcomes.** Usually an order-dependent test (it
  needs an earlier test's setup, so it fails when a mutant runs only a few
  tests), or coverage naming tests pytest no longer collects. `fermut show
  <id>` prints the reason. See
  [errored outcomes](../reference/troubleshooting/errored-outcomes.md).
- **Score wobbles between identical runs.** Hypothesis seed isn't
  pinned, or you have order-dependent tests. Pin
  `hypothesis_seed` in `fermut.toml`; for flaky tests see
  [Flaky tests](../reference/troubleshooting/errored-outcomes.md#flaky-tests).
  See [score swings](../reference/troubleshooting/score-swings.md).
- **`--diff-only` fails with a git error.** Shallow clone (`git
  clone --depth 1`, or CI checkout with `fetch-depth: 1`) means
  the base or merge-base isn't reachable. Fetch full history. Zero
  mutants with no error usually means you're on the base branch. See
  [diff-only empty](../reference/troubleshooting/diff-only-empty.md).
- **Lots of timeouts.** Some tests don't terminate cleanly under
  arithmetic mutants (infinite loops on boundary-shifted
  conditions). Those already count as detected. If slow but correct
  tests time out, raise `--timeout-factor` (the limit is
  `3 × baseline + 5 s`, capped at `--timeout` when you set one), or that
  `--timeout`.
- **Score lower than expected.** Not a bug. Even mature libraries
  score 67–86%; see the note above the "What can go wrong" header.
- **Run is much slower than the wall-clock table.** Check that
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
  See [Coverage](../guides/coverage.md#generate-coverage-with-per-test-contexts).

For everything else, see the
[troubleshooting reference](../reference/troubleshooting/index.md).

## 3. Inspect survivors

```sh
fermut show                          # list what the last run didn't kill (default)
fermut show --status survived        # list survivors only
fermut show --all                    # list every outcome
fermut show --format ids             # one key per line, for `fermut run --mutant`
fermut show 42                       # detail view for outcome #42
fermut show my-mutant                # match by substring of mutant id
fermut show baseline.json 42         # read a saved --json report instead
```

Every `run` writes `.fermut/last.json`; `show` (alias `results`), `next`,
`explain`, `suggest` and `autofix` read it when no report is given.

Each mutant has a stable identifier called its
[`mutant.id`](../concepts/glossary.md#mutant-id) — it follows the grammar
`<file>@<byte-offset>:<operator>:<original>-><replacement>`, e.g.
`/home/me/proj/src/calculator.py@216:boundary-shift:<=-><` (the path is
absolute). It's the key the cache and the
sharded-run dedup use, and it's what `fermut show` matches when
you pass a substring as the selector.

The detail view prints file:line, operator, status, the mutation range,
and a unified diff against the working copy. Open the top survivor,
write a test that fails on that diff, re-run. That's the inner loop.

For the full decision tree on each survivor — kill it, mark it as
equivalent, or delete the dead code — see
**[Survivor triage](../guides/survivor-triage.md)**.

For richer reports later:

```sh
fermut run src/ --tests tests/ \
    --json report.json \
    --html report.html \
    --markdown report.md
```

The Markdown file is what `fermut pr-comment` posts to a PR. The HTML
file is self-contained — open locally or upload as a CI artifact.

## 4. Tighten the loop

Once you can read survivors, the next thing to optimize is cycle
time. The dev-loop one-liner:

```sh
fermut coverage && fermut run src/ --tests tests/ --diff-only main --watch
```

`--diff-only main` scopes mutation to your branch's changes;
`--watch` re-runs on every save to a source or test file. Full walkthrough including
coverage regeneration, `fermut list` dry-runs, and "when the loop
is still too slow" levers lives in
**[Tightening the inner loop](../guides/inner-loop.md)**.

## 5. Watch the trend

`fermut trend` reads `.fermut/history.jsonl` (one line per run, appended
automatically) and prints score trajectory:

```sh
fermut trend
```

```
history: /work/project/.fermut/history.jsonl (5 entries)

score: ▅▆▇▇▇   62.5% → 92.0%  (+29.5 pts)
streak: ↑ improving (4 runs in a row)

  timestamp              score  kill  surv    to      delta git
  2026-05-01T10:00:00    62.5%    10     6     0          — main@aaa1111
  2026-05-03T10:00:00    71.4%    15     6     0       +8.9 main@bbb2222
  2026-05-10T10:00:00    80.0%    20     5     0       +8.6 main@ccc3333
  2026-05-20T10:00:00    85.7%    24     4     0       +5.7 main@ddd4444
  2026-06-01T10:00:00    92.0%    46     4     0       +6.3 features/coverage@eee5555
```

After a handful of inner-loop iterations, run `fermut trend --limit 10`
in another terminal to see whether the score moves the right direction.
Tracking the trajectory is more useful than chasing a fixed target.

## Next — rolling out to the team

Solo loop proves the value on one branch. To make it stick across the team:

- **[Rolling out to a team](../guides/projects.md)** — five-step rollout:
  baseline → profile → measure-only CI → gate → tighten. Tells you how
  to avoid the "ship a noisy gate, team hates mutation testing" trap.
- **[Coding agents](../guides/coding-agents.md)** — if AI agents are
  writing tests in your workflow, this is the tuning guide for the
  inner loop they should run.
- **[Features](features.md)** — short tour of what else fermut can do.
- **[Concepts → mutation testing](../concepts/mutation-testing.md)** —
  what the score actually means.
- **[CLI reference](../reference/cli/index.md)** — every flag.
- **[Configuration reference](../reference/configuration.md)** — every
  TOML key.
