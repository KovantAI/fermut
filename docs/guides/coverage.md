# Coverage

How to enable coverage-based per-mutant test selection — the single
biggest wall-clock win on slow test suites.

`coverage` and `pytest-cov` are
[required prerequisites](../getting-started/installation.md#prerequisites);
`fermut doctor` reports either as `[fail]` when missing. The reason
is below.

## The easy path: `fermut coverage`

You don't have to remember the pytest-cov incantation. Run:

```sh
fermut coverage
```

It discovers your source and tests from `fermut.toml` / `pyproject.toml`
(same walk as `run`), runs the suite under coverage, and writes a
`.coverage` database fermut reads directly.

The first run measures the whole suite. **Every run after that only
re-measures the test files you changed** and appends them in — so
adding one test costs that file's runtime, not a full-suite sweep:

```sh
# edit tests/test_orders.py, add a case…
fermut coverage            # re-runs only test_orders.py, updates .coverage
fermut run                 # finds .coverage and keeps it fresh
```

This solves the "coverage goes stale the moment I add a test" problem:
re-running the entire suite for one new test is exactly what `fermut
coverage` avoids. Modified tests are handled correctly too — their old
coverage is purged before re-measuring, so a test that now touches
fewer lines can't leave behind phantom coverage.

### Faster full rebuilds with rstest

pytest runs coverage in a single process: pytest-xdist workers race on
the data file and lose the per-test contexts. When the project's venv has
the `rstest` binary (or `runner = "rstest"`), `fermut coverage` runs the
full rebuild on
[rstest](https://github.com/KovantAI/rstest)'s worker pool instead, whose
merge keeps every test's context. On a 569-file project that
took the rebuild from 831 s to 262 s with the same contexts. Only coverage
switches: mutants still run under your configured `runner`. Incremental
refreshes still run in one process, since they touch a few files. pytest-cov
is still required (and with it the `pytest` package): rstest loads it into
its vendored pytest.

```sh
uv add --dev rstest
fermut coverage --full     # "Measuring coverage with rstest."
```

`auto` keeps pytest when the venv's pytest is older than 9: rstest runs
its bundled pytest 9, and a suite pinned below it can fail collection and
leave the database nearly empty (click and flask both did).

Suites that finish in a few seconds gain little; markupsafe's 3 s suite
ran 2× slower on rstest, which spends that long starting its workers.
Measured full rebuilds, pytest → rstest: pyjwt 5.4 → 3.2 s, starlette
6.1 → 3.8 s, healthchecks 18.3 → 9.1 s, typer 57.5 → 13.9 s.

To pin the tool either way, set `coverage_runner = "pytest"` (or
`"rstest"`) under `[tool.fermut]`, or pass `fermut coverage --runner
pytest` for one run; the flag beats the config.

The rest of this page covers the manual pytest-cov recipe (for CI
pipelines that already generate coverage their own way) and how the
filter uses the result.

## Auto-discovery and precedence

For the common case you configure **nothing**: generate a `.coverage`
database (via `fermut coverage` or `COVERAGE_CORE=ctrace pytest --cov=src --cov-context=test`)
at the project root and run fermut — it auto-discovers the `.coverage`
SQLite DB there and uses it. Auto-discovery is guarded: the file is only
picked up if it sniffs as a real SQLite database.

fermut resolves the coverage source in this precedence order:

1. **CLI `--coverage <path>`** — an explicit flag always wins.
2. **Config `coverage = "…"`** in `fermut.toml` / `pyproject.toml`.
3. **Auto-discovered `.coverage`** SQLite DB at the project root.
4. **None** — no coverage, so every test runs against every mutant.

`--no-coverage` disables coverage selection entirely, overriding
auto-discovery and config.

### Freshness guard

Stale coverage narrows each mutant's test set from outdated data —
mutants on lines you edited (or tests you added) after the coverage was
recorded get wrongly skipped, producing false survivors or a vacuous
100%. fermut guards against this before every run. When `fermut coverage`
wrote the file, it compares **content** against the hashes in its
`.coverage.fermut-fingerprints.json` sidecar, so a `git checkout` that
restores identical bytes isn't a change. Otherwise (a bare pytest-cov
`.coverage`) it compares the file's mtime against every `.py` under your
source root and tests directory.

- **The project root's `.coverage`, written by `fermut coverage`, is refreshed**,
  whether auto-discovered or named in the config (`coverage = ".coverage"`).
  `fermut run` re-runs only the test files the change invalidated, then
  uses it (on pyjwt, one edited function: 6 test files, a few seconds,
  instead of a 311 s run without selection).
- **A stale one that `fermut coverage` didn't write is ignored**, and so is one
  whose refresh failed. fermut declines to
  narrow test sets with data it can't trust and runs *without* coverage
  selection (correct, just slower). It logs a warning with the refresh
  command and repeats it under the summary line.
- **A stale file passed with `--coverage`, or a config key naming any other
  file, is still used, with a warning.** You named the file, so
  fermut obeys, but flags that survivors on changed lines may be false
  and tells you to regenerate. It is never refreshed for you.

Refresh by hand with `fermut coverage` (incremental) or
`COVERAGE_CORE=ctrace pytest --cov=src --cov-context=test`. The mtime check is permissive: if
timestamps can't be read it never blocks a run.

## Reading `.coverage` directly vs `coverage.json`

fermut accepts **either** coverage.py's native `.coverage` SQLite
database **or** a `coverage.json` export — it sniffs the file's format,
so `--coverage .coverage` and `--coverage coverage.json` both work.
Auto-discovery only looks for `.coverage`; the JSON export is the
legacy/manual path you point at explicitly.

Prefer `.coverage` (what `fermut coverage` writes, and what fermut reads
directly with no export step) on large suites. The JSON export repeats
every pytest node id on every line it touched; a test crossing 500 lines
stores its id 500 times. A multi-GB `coverage.json` is typically tens of
MB as SQLite, because the database stores each node id once and records
lines as a compact bitmap. fermut also skips the slow `coverage json`
export step entirely when reading the database.

## Why coverage matters

Without coverage, fermut runs the **entire** test suite against every
mutant. For a project with 500 mutants and a 30-second test suite,
that's 4 hours of CI per run.

With coverage, fermut runs only the tests whose execution **touched
the mutated line**. Measured: pyjwt went from ~392 s to ~47 s (~8×) and
typer from ~2174 s to ~214 s (~10×)
([benchmarks](../reference/benchmarks.md#the-coverage-filter-is-what-makes-fermut-fast)).

The slow path isn't just slower — it's the difference between
"runnable in a PR loop" and "runnable nightly only." That's why
coverage is a hard requirement, not a tuning knob.

## Generate coverage with per-test contexts

The contexts are mandatory — they're how fermut knows *which* test
exercised the line, not just *that* some test did.

```sh
COVERAGE_CORE=ctrace pytest --cov=src --cov-context=test
```

That writes a `.coverage` database at the project root. fermut
auto-discovers it there — no export step, no flag. Or, manually, add a
`coverage json -o coverage.json --show-contexts` export and point fermut
at `--coverage coverage.json` (the legacy JSON path).

`--cov-context=test` (from the `pytest-cov` plugin) tags each covered
line with the pytest nodeID — `tests/foo_test.py::test_bar` — which is
exactly the selector fermut feeds back to pytest when narrowing the
run per mutant. This is the per-test-context requirement for the
`.coverage` path; on the manual JSON path the equivalent is the
`--show-contexts` flag on the export.

!!! warning "Python 3.14: set `COVERAGE_CORE=ctrace`"
    From Python 3.14, coverage.py measures with `sys.monitoring`
    (`core=sysmon`) by default, and that core can't record per-test
    contexts: each line is credited only to the first test that ran it.
    fermut then runs too few tests per mutant and can report false
    survivors. `COVERAGE_CORE=ctrace` picks the core that records them
    (on older Pythons it is already the default, so the prefix is
    harmless). `fermut coverage` sets it for you unless `COVERAGE_CORE` is
    already set. In PowerShell: `$env:COVERAGE_CORE = "ctrace"` before
    running pytest. When a `.coverage` built without it has at least 10
    tests and no line shared by two, `fermut run` warns that it "looks
    incomplete".

> **Watch out for `coverage run --context=test`.** Coverage.py's own
> `--context=LABEL` flag sets a *single static label* for the whole run
> — every line gets tagged `"test"`, with no per-test resolution. It
> looks like it works (`--show-contexts` produces a non-empty file)
> but fermut can't select tests from it. Use the `pytest-cov` recipe
> above.
>
> The other dynamic option, `dynamic_context = test_function` in
> `.coveragerc`, *does* produce per-test contexts — but as dotted
> Python module paths (`tests.foo_test.test_bar`), not pytest
> nodeIDs. fermut feeds these straight to pytest as test selectors,
> which then fails with "file or directory not found" because the
> dotted form isn't a valid pytest selector. Stick with pytest-cov.

## Wire it into `fermut run`

With a `.coverage` at the project root, nothing to wire — fermut
auto-discovers it:

```sh
fermut run src/ --tests tests/
```

Point at a specific file when it lives elsewhere or you're using the
legacy JSON export:

```sh
fermut run src/ --tests tests/ --coverage build/coverage.json
```

fermut never refreshes a file passed by flag, so don't use it for the project
root's `.coverage`. To name that one, set it persistently in `fermut.toml`:

```toml
coverage = ".coverage"
```

The `pr-gate` profile sets this by default.

## What the filter does

For each mutant:

1. Find the source line the mutant targets.
2. Look up the per-test contexts that hit that line. If there are none,
   retry on the **first line of the enclosing statement** — see
   *Continuation lines* below.
3. If **no test** touched either line → the mutant is skipped (it would
   always survive — there's nothing to kill it).
4. Otherwise, narrow the pytest invocation to **only those tests** by
   passing their node ids as positional arguments
   (`pytest … tests/test_a.py::test_x tests/test_b.py::test_y`).

Mutants dropped at step 3 appear in the JSON report as outcome
`skipped` with `filter: "coverage"`, alongside skips from the ty /
ruff / diff / sample filters. Counted in the `skipped` summary; not
counted toward the mutation score.

### Continuation lines

coverage.py records execution per **statement**, so a line in the middle
of a multi-line statement can be missing from the coverage data even
though the statement around it ran. The clearest case is a collection
literal:

```python
DEFAULT_ITEMS = [          # line 1 — the only line coverage records
    ("a", "read"),         # line 2 — mutants land here
    ("b", "write"),        # line 3
    ("c", "write"),        # line 4
]
```

CPython (measured on 3.12–3.14) folds a list of three or more constant
elements into a single constant load attributed to line 1, so lines 2–4
never get a line event — no test
can put a context on them, not even one that reloads the module inside
the test.

The filter therefore falls back to the head line of the mutant's
enclosing statement. A test that asserts on the data kills the mutants
that change it; without the fallback every mutant on a data-only diff
inside such a literal is dropped as "uncovered", and no test can rescue
it.

Per-mutant test selection uses the same lookup, so a mutant admitted
via its statement head runs against the tests that executed that
statement.

## Refreshing the coverage file

Coverage becomes stale when you add a test or move code between files.

Locally, the fast refresh is `fermut coverage` — it re-measures only
the changed test files and updates `.coverage` in place:

```sh
fermut coverage && fermut run src/ --tests tests/
```

In CI, regenerate at the start of every run. Generating `.coverage`
directly, which fermut auto-discovers:

```sh
COVERAGE_CORE=ctrace pytest --cov=src --cov-context=test && \
  fermut run src/ --tests tests/
```

Or, manually, when your pipeline produces a JSON export its own way:

```sh
COVERAGE_CORE=ctrace pytest --cov=src --cov-context=test && \
  coverage json -o coverage.json --show-contexts && \
  fermut run src/ --tests tests/ --coverage coverage.json
```

An explicitly passed `.coverage` (or `coverage.json`) that is stale is
still used, with a warning, and can wrongly skip mutants on lines your
new tests exercise. Always refresh before a mutation run that follows a
test change. (A stale auto-discovered file is refreshed or ignored; see
[Freshness guard](#freshness-guard).)

## CI: combining coverage + diff-only

The PR-gate sweet spot is **both** filters at once:

```sh
fermut run src/ --tests tests/ \
    --diff-only origin/main \
    --coverage .coverage
```

- `--diff-only` narrows the *mutants* to changed lines.
- `--coverage` narrows the *tests* per remaining mutant — and, as a
  side effect, keeps the verdict cache alive across pushes: a cached
  verdict is only invalidated when one of the mutant's covering test
  files (or its `conftest.py` chain, or a shared support file) changes,
  not on every test edit. See
  [Test-suite invalidation](../concepts/caching.md#test-suite-invalidation).

This is what the `pr-gate` profile sets. See
**[CI recipes → GitHub Actions](integrations.md#github-actions)**
for the full workflow.

To stop CI rebuilding coverage full-suite every run, and to shrink the
index to just the changed files, see
**[Coverage in CI](ci-coverage.md)**
— cache the `.coverage` DB so the refresh stays incremental (Recipe A),
scope `--cov` to the changed subtree (Recipe B), or build one
authoritative baseline on `main` that every PR restores read-only
(Recipe C).

## Pitfalls

- **Not enough contexts.** `pytest-xdist` (`-n auto`) breaks per-test
  contexts. `fermut coverage` passes `-n0` when xdist is installed; if
  you build coverage with your own `pytest --cov` command, add `-n0`
  yourself.
- **Coverage of integration tests.** If your tests hit `src/` only
  via a network call (FastAPI test client, etc.), the per-test
  context will see the right lines — but only if coverage is
  collected *in-process*. A test that runs the code in a child
  Python (`subprocess.run([sys.executable, ...])`) is not credited
  to that test by default, so fermut never selects it. `fermut coverage
  --subprocess` credits it: with coverage.py 7.13+ (it ships the `.pth`
  hook that starts measurement in the child), or with any version for a
  child that runs `python -m coverage run` itself. It is off by default
  because each mutant then runs every test that spawns a child touching
  its line: on typer about 650 more tests per mutant, and 8× the run
  time. A child is credited to the test phase it exits in, so a server a
  session fixture starts is credited to the last test (whose teardown
  stops it), not to every test that called it.
- **Stale coverage file.** A mutant on a line your fresh test
  exercises will be wrongly skipped if an explicitly passed `.coverage`
  (or `coverage.json`) predates the test; fermut warns but still uses
  it. Re-generate. (Auto-discovered files are refreshed or ignored; see
  [Freshness guard](#freshness-guard).)
- **`[paths]` that coverage can't combine.** pytest-cov writes parallel
  data files and combines them into `.coverage` when the session ends. A
  `[paths]` (`[tool.coverage.paths]`) entry whose first path has a
  wildcard, such as `source = ["*/site-packages", "src"]`, makes that
  combine fail (`Result path must not contain wildcards`) after every test
  passed. `fermut coverage` then combines the leftover
  `.coverage.<host>.<pid>…` files itself, without the project's coverage
  config, and warns. To silence the warning, fix the entry or give
  pytest-cov a config without it:
  `fermut coverage --pytest-arg=--cov-config=<file>`. If fermut's own
  combine fails too, `fermut coverage` exits 3 and names the files.

## Where next

- **[Filters](filters.md)** — `--diff-only`, `--since`, `--ops`,
  `--sample`, inline ignore markers.
- **[CLI → coverage integration](../reference/cli/run-test-selection.md)**
  — exact flag behavior.
