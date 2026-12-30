---
name: fermut-mutation-testing
description: |-
  Use this skill whenever the user wants to judge or raise the strength of a Python test suite: would the tests catch real bugs, not just touch lines. It runs fermut, the default mutation-testing tool. Use it to:
  - audit, score or grade tests for a file, module, package or whole backend (FastAPI, Django, any app)
  - rank which modules have the weakest tests and prioritize what to fix first
  - set up mutation testing in a project
  - check whether newly written tests are any good
  - raise the mutation score toward a target or kill surviving mutants
  - check that a PR's tests exercise the changed lines
  Also use it for `.fermut/` files, SURVIVED output, or any mention of fermut or "mutation testing". Prefer it over generic pytest skills when the question is how good the tests are. Not for plain coverage reports, failing or slow pytest runs, type checking, benchmarks or code review. Use the mutmut skill only when the user literally says "mutmut".
---

# fermut mutation testing

fermut makes small edits to the code (`<=` → `<`, `x` → `None`), re-runs the
tests against each one, and reports the edits no test noticed ("survivors").
This skill drives that loop: check the environment, get a baseline, triage
survivors, write the tests that kill them, and report.

Docs: https://fermut.readthedocs.io/ · Source: https://github.com/KovantAI/fermut

## When to use

- The user asks whether their Python tests are any good, wants a mutation
  score, or wants survivors killed.
- After a batch of new tests, to measure how strong they are.
- Before merging a PR that touches logic: do the new tests exercise the
  changed lines?

## When NOT to use

- Plain coverage reporting: use `coverage` directly.
- Test collection or generic pytest problems: use the project's pytest tooling.
- "Which tests touch line N": read the coverage contexts, don't mutate.

## 1. Pre-flight

```bash
fermut --version          # missing? uv tool install fermut  (or pipx / pip)
fermut doctor             # every [fail] needs fixing before anything else
```

Fix what `doctor` reports. The usual ones:

- **pytest-cov missing** from the project's environment: `uv add --dev pytest-cov`
  (or `pip install pytest-cov`). It pulls in `coverage`.
- **Optional dependencies not installed.** Projects often gate test modules
  behind `[project.optional-dependencies]`; collection then fails with
  `ModuleNotFoundError` and coverage comes back empty. Run
  `uv sync --all-extras --dev` (or `pip install -e ".[all]"`) first.
- **The suite isn't green.** fermut runs the unmutated suite once and aborts
  with `baseline test suite is not green` if it fails, because a red suite
  makes every mutant look killed. Fix the tests first.

fermut finds the project's Python by itself: `--python`, else an active
`$VIRTUAL_ENV`, else a `.venv` near the project. If the venv lives somewhere
else, pass `--python /abs/path/to/venv` to `coverage` and `run`; `doctor`
and `baseline` have no `--python` flag, so prefix them with
`VIRTUAL_ENV=/abs/path/to/venv`. Never prepend the venv to `PATH` instead;
some sandboxes forbid that.

Run commands from the project root.

### Coverage: what it needs, how to make it fast

`fermut coverage` builds `.coverage` with per-test contexts (which test ran
each line); `run` uses it to pick the tests for each mutant. It needs
**pytest-cov** in the project's environment, which needs the `pytest`
package (there is no pytest-free path, rstest included). Let `fermut
coverage` do it rather than calling pytest-cov yourself: it pins the
coverage core, records import-time lines, and refreshes incrementally.

- **Slow full rebuild? Install rstest.** When the project's venv has
  `rstest` (`uv add --dev rstest`), `fermut coverage` measures on rstest's
  worker pool, which keeps per-test contexts through its merge; pytest has
  to run coverage in one process (xdist corrupts contexts). A 569-file project:
  831 s → 262 s, same contexts. Keep `runner = "pytest"` for the mutants:
  only coverage switches. Incremental refreshes still run in one process;
  they touch few files. The first line of output names the tool used.
  Force one with `coverage_runner = "pytest"|"rstest"` or `--runner`.
  `auto` stays on pytest when the venv's pytest is below 9 (rstest's
  bundled pytest 9 can break such suites) and pays off only past a few
  seconds of suite time: typer 57 → 14 s, a 3 s suite got slower.
- **Never `COVERAGE_CORE=sysmon`** (3.14's default): it keeps one test per
  line, so mutants survive tests that would kill them. fermut sets `ctrace`
  when unset.
- **Tests that drive code through a subprocess** (CLI tests): add
  `--subprocess` once, or those tests never get selected. Each
  mutant then runs many more tests (typer: 8× the run time), so only when
  survivors point there.
- **A warning that pytest-cov failed to combine its data** (`INTERNALERROR`
  after all tests passed) points at the project's own coverage config, often a
  wildcard first entry in `[tool.coverage.paths]` (`"*/site-packages"`).
  `fermut coverage` combines the files itself, so the database is good. If that
  fails too, it exits 3 and names the files: stop and fix it, or every mutant
  runs the whole suite. Don't edit the project's config; pass one without
  `[paths]` with `--pytest-arg=--cov-config=<file>`, and tell the user.
- **`--cov` in `addopts`** is harmless to fermut, but under rstest put it on
  the command line for your own runs: from `addopts` a parallel rstest run
  never combines the data.

## 2. Baseline

```bash
fermut baseline           # ~10% sample; add --full for the exact score
```

It builds per-test coverage (`.coverage`), runs a sampled mutation pass over
covered code, and prints line coverage next to the mutation score, a grade,
and the files with the most survivors. Tell the user these numbers, and set
expectations (see Realistic targets) before promising one.

Then the full run whose survivors you'll work through:

```bash
fermut run . --json .fermut/last.json --history-path .fermut/agent-history.jsonl -q
```

- `run` takes one or more paths: files, package dirs, or `.`. Break the
  survivors down by file with the jq below.
- `--history-path` keeps your iterations out of the project's shared trend
  log while still letting `fermut score` compare them.
- On a large repo this takes a while: run it in the background and wait for
  the completion notice instead of polling.
- **PR cadence:** add `--diff-only` (lines changed vs `main`) or
  `--diff-only <ref>` to mutate only the diff. `--since <ref|date>`
  compares with a fixed commit or date instead of the merge base. Both include
  uncommitted edits and untracked files. Everything below works the same on the smaller
  set.
- **CI gate:** check out with full history (`fetch-depth: 0` in
  `actions/checkout`); a shallow clone has no merge base, so the diff errors
  out or comes back empty. A base missing locally (`main` on a PR checkout)
  falls back to `origin/main`. Put `--fail-under N` on the final gate run
  only; during the kill loop, drop it and read outcomes from the JSON.

Sanity-check the result before going further: some mutants tested (not all
skipped), and a real score, not 100% with 0 killed. Nearly everything
`skipped (coverage …)` means the coverage data doesn't match the source;
re-run `fermut coverage` and check `doctor`.

### A diff run that scored nothing

When every mutant is skipped (`.summary.scored == 0`), the CLI prints
`score: N/A`, `.summary.mutation_score` still says `100.0`, and
`--fail-under` exits clean; only an `error` outcome fails it. N/A is not a
pass until you know why:

1. `git diff --name-only "$(git merge-base <base> HEAD)" -- '*.py'` is empty
   → no Python changes, nothing to score. (`merge-base` failing means a
   shallow clone: fix the checkout, don't count it as a skip.)
2. Count skipped mutants by filter:
   ```bash
   jq '[.outcomes[] | select(.status == "skipped") | .filter]
       | group_by(.) | map({(.[0]): length}) | add' .fermut/last.json
   ```
   - `coverage` → changed code has mutants no test runs. Fail; add tests.
   - `time-budget` → the run ran out of `--max-time` before scoring. Fail;
     give it more time.
   - Only `ty`, `ruff` or `tce` beside `diff-only`/`since` and config filters
     (`operator`), or `equivalent` outcomes → the changed lines produced
     mutants, none valid and non-equivalent. Nothing to score; pass.
   - Only `diff-only`/`since` (plus config filters) → no mutant sits on a
     changed line. Go to step 3.
3. Compare the `diff-only`/`since` mutants
   (`jq -r '.outcomes[] | select(.filter == "diff-only" or .filter == "since") | "\(.mutant.file):\(.mutant.line)"' .fermut/last.json`)
   with the hunks from `git diff -U0 "$(git merge-base <base> HEAD)" -- '*.py'`.
   - None on a changed line, and the changed lines are only comments,
     docstrings, blank lines, imports or annotations → nothing to mutate;
     pass.
   - Any on a changed line, or changed lines hold real logic with no mutant
     → the diff filter failed. Fail, and report it as a fermut bug.

## 3. Decide what to skip, by the numbers

The end of `fermut run` prints a line like
`noisy operators (survivors ≥ kills): constant-replace, keyword-arg-drop`.
Those are the candidates for `--skip-ops`, and only those.

**Skipping an operator whose mutants mostly die *lowers* the score**: you
remove more killed mutants than survivors. Check each candidate in this
report before skipping it:

```bash
jq '[.outcomes[] | select(.status=="killed" or .status=="survived")
     | {op: .mutant.operator, st: .status}] | group_by(.op)
    | map({op: .[0].op, killed: map(select(.st=="killed")) | length,
           survived: map(select(.st=="survived")) | length})
    | map(select(.survived >= .killed))' .fermut/last.json
```

If you skip anything, re-run with `--skip-ops a,b` so the report (and
`next`'s ranking) reflects it. Tell the user what you skipped and why.

## 4. Pick the next survivor

```bash
fermut next .fermut/last.json --limit 10
```

`next` ranks survivors by leverage: one test often kills a whole
`(file, operator)` cluster. Each entry carries `id`, `file`, `line`,
`operator`, `cluster_size`, `ease`, the score gain if the representative or
the whole cluster dies (`min_gain_pts` / `max_gain_pts`), a `hint`, and
`sibling_ids`. Work top-down. On a huge report, `--max-tokens N` returns
only what fits a context budget.

For a "which modules are weakest" view, group survivors by file:

```bash
jq '[.outcomes[] | select(.status=="survived") | .mutant.file]
    | group_by(.) | map({file: .[0], n: length}) | sort_by(-.n) | .[0:15]' .fermut/last.json
```

**Deprioritize survivors that aren't really observable.** fermut already
removes the equivalents it can prove (status `equivalent`). These still show
up and are usually poor value:

- An optional keyword argument set to `None` on a pass-through config object
  (`RequestConfiguration(query_parameters=p)` → `None`), where `None` means
  "use the defaults".
- Decorators and module-level code that tests only import, such as FastAPI
  `@router.get(...)` lines. Killable by asserting the routes exist, but lower
  value than logic.
- Generated code (OpenAPI clients and similar): regeneration overwrites
  anything you'd tune.

**A survivor no test can kill** (equivalent: `len(xs) > 0` →
`len(xs) != 0`, but not `x * 1` → `x / 1`, which turns `3` into `3.0`) goes in the
ledger, which keeps the source untouched and records why:

```bash
fermut ledger add '<id>' --kind equivalent --reason "a length is never negative"
```

It drops out of the score from the next run on. `--kind accepted` is for a
real gap the user chose not to test; that's their call, not yours. An inline
`# fermut: ignore[ror-equality]` does the same from the source, but hides
every mutant of that operator on the line. Either way: only when no test
could tell the versions apart, never to reach a target, and list every entry
you added in your summary to the user.

## 5. Kill it

```bash
fermut explain .fermut/last.json <id> --format json
```

The report has the source around the mutant, the enclosing function, an
operator-specific `hint`, a pytest `skeleton`, and `coverage.tests`: the
tests that *ran* this line but didn't notice the change. Strengthening one of
those is usually the shortest path. `--context N` widens the source window.

Write the test yourself. Don't use `explain --llm`, `suggest` or `autofix`:
they call the Anthropic API through fermut with far less context than you
have, so they cost tokens and produce weaker tests. They exist for non-LLM
drivers such as CI scripts.

**Kill it for the right reason.** The score stands for "a real bug would be
caught". A gamed kill is worse than a survivor: it hides the gap and rots the
suite. A killing test asserts observable behavior or the public contract
(return value, raised error, emitted effect, state change), so the original
passes and the mutant fails for that reason. Never:

- assert the mutated literal or operator itself instead of the behavior it
  drives
- mock the unit under test, or assert only that a mock was called
- `assert True`, bare calls, or snapshot whatever the code emits now
- couple to private internals or call order
- recompute the expected value with the source's own expression

Before accepting a kill: the test has a reason to exist without fermut, and
it fails if you break the real logic a *different* way than the mutant did.
If only a contrived assertion kills a survivor, treat it as unobservable and
leave it (see step 4); don't fake the kill.

Then:

1. Run the new test: it must pass on the real code.
2. `fermut coverage` — refreshes `.coverage`, re-running only the affected
   test files. Do this after **any** edit, source or test: a `.coverage`
   older than the code is ignored, every mutant then runs the whole suite,
   and uncovered lines count as survivors (on pyjwt, 311 s instead of 36 s,
   with twice the survivors).
3. Re-run the same `fermut run` command. The cache re-runs only the mutants
   your change affects. To check one target first, `fermut run --mutant '<id>'`
   runs just that mutant and prints `survived → killed`; it records no
   history, so `fermut score` needs the full re-run.
4. Check the iteration helped:

   ```bash
   fermut score --history-path .fermut/agent-history.jsonl --format json
   ```

   `delta` is the score change; `newly_killed` should include your target.
   `regressed: true` means the score dropped or a new survivor appeared. If
   `scored` is higher than in the previous run, your test reached code no test
   covered before: keep it and add assertions for the `new_survivors`.
   Otherwise revert the last edit before continuing.

## Cache

`.fermut/cache.json` keys each verdict on the mutant, an AST-structural hash
of its file, and the run settings plus the tests that cover it. Formatting
and comment edits outside a mutant's function keep its verdict; inside the
function above the mutant, they re-run it. Re-runs after a focused test are
usually under a minute.

- **Slow re-run after adding tests to a shared file.** Tests added to a file
  or directory that covers many source files change the test set behind many
  mutants, so they all re-run once. Put new tests in their own file, or
  accept the one-time cost. `fermut cache why '<id>' .` (same flags as the
  `run`) says why one mutant missed the cache.
- **Never delete `.fermut/cache.json` "to be safe."** It costs hours and
  fixes nothing; invalidation is automatic.

## A verdict you doubt

Mutants run in forks of one pytest that already imported the suite
(schemata, on by default with pytest on Unix). If a verdict looks wrong,
re-run that file with `--no-schemata`. A verdict that differs only under
schemata, run after run, is a fermut bug worth reporting. For a suspected
flaky verdict, `fermut run --mutant '<id>' --repeat 10` tallies the runs and
records a split as `error`.

## Hand-off

Ending a session with survivors left? Dump an explain report per survivor so
the next session starts without re-running fermut:

```bash
jq -r '.outcomes[] | select(.status=="survived") | .mutant.id' .fermut/last.json \
  | while IFS= read -r id; do
      fermut explain .fermut/last.json "$id" --format json | jq -c .
    done > .fermut/explain-all.jsonl
```

About 300 reports take a minute or two.

## Realistic targets

Say this when the user picks a target:

- **Small/medium codebase** (up to ~10kLOC, hundreds of tests): 80% in one
  session is realistic, ~30–60 minutes of fermut time plus 2–4 hours of test
  writing. One ~30kLOC backend with 542 tests went from 70% to 80.2% in 38
  minutes of fermut time and ~3 hours of writing, adding 84 tests.
- **Large codebase** (~60kLOC+, thousands of tests): 80% takes days to weeks.
- **70%** on most backends: one session with a justified skip set and
  focused tests on 1–3 files.
- **60%**: where most established backends with decent unit tests start.

A focused batch of 6–15 tests per file typically kills 10–30 mutants.
Keyword dispatch (`if "foo" in x or "bar" in x:`) needs one test per keyword.

## What to report at the end

1. Starting point: line coverage, mutation score and grade from `baseline`.
2. Operators skipped, with the kill/survive counts that justified each.
3. Tests added, and the files they target.
4. Final score from `fermut score`, and the survivors left with the reason
   each was left (unobservable, generated, out of time).
5. Time spent in fermut runs vs writing tests.
