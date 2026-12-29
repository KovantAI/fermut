# Migrate from mutmut

For projects already running [mutmut](https://github.com/boxed/mutmut)
that want to move to fermut. Starts with what you give up, then covers
config, ignore markers, CLI flags and operator names, and ends with a
[measured before and after](#worked-example-werkzeug).

If you're still deciding whether to switch, start with the
[landscape](../concepts/landscape.md) page — it's the honest
side-by-side.

## What you lose

Check these before you spend time on the rest:

- **Your results and score history.** mutmut's verdicts and mutant ids don't
  carry over. The first fermut run is a full one, and its score counts
  [different mutants](#why-the-scores-differ), so set any CI threshold again.
- **`mutmut browse`.** There is no interactive terminal browser. `fermut show`
  lists survivors and prints their diffs; `fermut dashboard` is the visual view.
- **Per-mutant time estimates.** `fermut list --estimate` gives one total, from
  the timings of earlier runs; `mutmut print-time-estimates` lists each mutant.
- **Your choice of type checker (3.x).** `type_check_command` runs mypy, pyright
  or pyrefly; fermut only has its built-in `ty` filter.
- **Any test command (2.x).** fermut runs pytest, rstest or unittest, not an
  arbitrary `runner`.
- **`pre_mutation` / `post_mutation` hooks and `dict_synonyms` (2.x).** See
  [What doesn't translate](#what-doesnt-translate).
- **Working without a coverage step.** mutmut finds each function's tests by
  itself. fermut needs `pytest-cov` and one `fermut coverage` run; without it,
  every mutant runs the whole suite.
- **First-run speed on small suites.** mutmut's first run was faster on
  markupsafe (~9s against ~15s) and pyjwt (~46s against ~53s), and level on
  more-itertools. fermut was faster on typer
  ([benchmarks](../reference/benchmarks.md#cold-runs-pinned-oss-repos)).

Ignore markers, skip patterns, file filters and test paths do carry over.

## TL;DR

The one-line migration:

```sh
fermut migrate mutmut
```

This reads `[tool.mutmut]` from `pyproject.toml` (or `[mutmut]` from
`setup.cfg`), writes a starter `fermut.toml`, rewrites
`# pragma: no mutate` comments to `# fermut: ignore`, and prints a "manual
review" report for anything it couldn't translate. Add `--dry-run`
to preview, `--pyproject` to write into `pyproject.toml` instead.
See **[`fermut migrate` reference](../reference/cli/migrate.md)**.

The rest of this page explains the mapping so you can read the
output (and the manual-review lines) with context.

## mutmut versions

mutmut's config changed twice. `fermut migrate mutmut` reads every
spelling, so you don't declare a version, and a block that mixes them
works too:

- **2.x** reads `[mutmut]` in `setup.cfg` or `[tool.mutmut]` in
  `pyproject.toml`: `paths_to_mutate`, `tests_dir`, `runner`, `backup`,
  `dict_synonyms`, and any `mutmut run` option such as `use_coverage`.
- **3.0** read only `setup.cfg`, with three keys: `do_not_mutate`,
  `also_copy` and `max_stack_depth`.
- **Later 3.x** reads `[tool.mutmut]` again and brought back
  `paths_to_mutate` and `tests_dir`. In 3.10 they are deprecated in
  favour of `source_paths` and `pytest_add_cli_args_test_selection`;
  mutmut still reads them, with a warning.

| What it means                | Older key (2.x, earlier 3.x) | Current key (3.10)                      | fermut output                |
|------------------------------|------------------------------|-----------------------------------------|------------------------------|
| Source root(s) to mutate     | `paths_to_mutate`            | `source_paths`                          | `source_root`                |
| Test directory               | `tests_dir`                  | `pytest_add_cli_args_test_selection`    | `tests`                      |
| Extra pytest flags           | `runner` (2.x)               | `pytest_add_cli_args`                   | `pytest_args`                |
| Restrict to covered lines    | `use_coverage` (2.x)         | `mutate_only_covered_lines = true`      | `coverage = ".coverage"`     |
| Type-check filter            | —                            | `type_check_command = [...]`            | built-in `ty` filter         |

### Shape differences worth knowing

- **mutmut 2.x accepts a bare string or comma list.** Examples:
  `paths_to_mutate = "src/"`, `paths_to_mutate = "src/, lib/"`. The
  second becomes `source_root = ["src/", "lib/"]`, as does a 3.x list
  or a multi-line `setup.cfg` value.
- **mutmut 3.x uses TOML lists.** `source_paths = ["src/"]`
  and `pytest_add_cli_args = ["-x", "-q"]` are the canonical forms.
  In `setup.cfg` they are one item per line. The migrator reads both.
  A quoted scalar in `pyproject.toml` is a config error in mutmut
  itself, so for `pytest_add_cli_args`, `only_mutate` and
  `do_not_mutate*` it goes under manual review rather than being split
  by guesswork.
- **`pytest_add_cli_args_test_selection` is a *list* of test paths.**
  It becomes `tests`, a list when there are several. Options written as
  one item (`--ignore=tests/slow`) move to `pytest_args`. Other options
  (`-m unit`) and node ids (`test_x.py::test_y`) go under manual
  review: `tests` takes directories and files, options belong in
  `pytest_args`. A `tests` list needs a fermut release newer than 0.11.0,
  as do a `source_root` list and `include`.
- **`runner` disappears in 3.x.** mutmut 3 runs only pytest and
  exposes its CLI via `pytest_add_cli_args*`. The
  migrator only writes a `runner` key when it translates a 2.x
  `runner` command; a pure 3.x config gets none, and fermut's default
  runner (pytest) applies.
- **`type_check_command` is configurable in 3.x** (mypy, pyright,
  pyrefly or ty, run once over mutmut's `mutants/` tree). fermut has no
  slot for an external type checker — it embeds `ty` and checks each
  mutant on its own, on by default — so the key lands in manual review
  with a pointer at `--no-ty-filter`.

If your project was on 2.x and the team has been gradually
porting keys to 3.x in the same `[tool.mutmut]` block, the migrator
reads both halves and merges them. When both spellings of the source key
are set, `source_paths` wins over `paths_to_mutate`, as in mutmut 3, unless
it is empty. If that drops a path, the dropped key is listed under manual
review with its value. `tests_dir` and `pytest_add_cli_args_test_selection`
both end up in `tests`: mutmut 3 runs the two together.

The other pairs don't conflict. Either of `use_coverage` /
`mutate_only_covered_lines` set to `true` turns coverage on, and
`pytest_add_cli_args`, `runner` and `--opt=value` items in the test selection
all contribute to the final `pytest_args` list.

## Ignore markers

mutmut and fermut both support inline skip markers, but the spelling
differs:

| mutmut                         | fermut                                        |
|--------------------------------|-----------------------------------------------|
| `# pragma: no mutate`          | `# fermut: ignore`                            |
| `# pragma: no cover, no mutate` (3.x: any `# pragma:` comment containing `no mutate`) | `# fermut: ignore  # pragma: no cover` |
| `# pragma: no mutate start` / `end` (3.x) | `# fermut: ignore-start` / `ignore-end` |
| `# pragma: no mutate block` (3.x) | `# fermut: ignore-block`                   |
| `do_not_mutate_patterns` (3.x) | `ignore_patterns` (same regexes)              |
| `do_not_mutate` (3.x)          | `exclude` (globs re-rooted under a single `source_root`) |
| (no operator scope)            | `# fermut: ignore[arith-op-swap]` (op-scoped) |

fermut's marker is also operator-scopable — `# fermut: ignore[arith-op-swap]`
silences only that operator on the line, where mutmut's pragma is
all-or-nothing. See **[Inline ignore](../reference/operators/inline-ignore.md)**.

`fermut migrate mutmut` does all of the above: it rewrites the pragmas
in place (region forms included) and writes `include` / `exclude` /
`ignore_patterns` into the generated config. In a combined pragma
(`# pragma: no cover, no mutate`) it keeps the other items. Review the diff before
committing; mutmut pragmas occasionally land on lines where the fermut
marker wants a narrower operator scope.

### Your known-equivalent mutants

mutmut has no "equivalent" status and no list of them: a team marks a
mutant it has judged equivalent with `# pragma: no mutate` on the line,
a `do_not_mutate_patterns` regex, or a `do_not_mutate` file glob.
The migrator carries all three over, so the mutants your team has
already triaged stay suppressed under fermut, with no re-triage.

If you instead kept the list outside mutmut (a spreadsheet of
`mutmut show` ids, say), it doesn't port. A mutmut id
(`module.x_function__mutmut_3`) is a per-function counter. A fermut id
(`file@offset:op:orig->repl`) is a byte offset. Neither one maps onto
the other. Re-check
the survivors from fermut's first run instead. fermut's equivalence
detector already settles many of them (see
[Equivalent mutants](equivalent-mutants.md)), and for the rest, mark
the line with `# fermut: ignore[op]`.

## Config

mutmut reads from `setup.cfg` `[mutmut]` or `pyproject.toml`
`[tool.mutmut]`. fermut reads from `fermut.toml` or
`pyproject.toml` `[tool.fermut]`.

**Use `fermut migrate mutmut`, not `fermut init`.** `migrate` reads your
mutmut block and translates it (the mapping below); `init` ignores it and
detects the layout from scratch, for projects with no config to carry
over. Run one, not both: each refuses to overwrite an existing fermut
config without `--force`. Once `migrate` has written the fermut config,
delete the mutmut block.

Common-key mapping:

| mutmut key                          | fermut equivalent                                                |
|-------------------------------------|------------------------------------------------------------------|
| `paths_to_mutate` (2.x, earlier 3.x) | `source_root` (or positional path on `fermut run`)              |
| `source_paths` (current)            | `source_root` (a string, or a list for several)                  |
| `tests_dir` (2.x, earlier 3.x)      | `tests`                                                          |
| `pytest_add_cli_args_test_selection` (current)| `tests` (a list for several); `--opt=value` items go to `pytest_args` |
| `runner` (2.x)                      | `runner` (`"pytest"` / `"unittest"`) + `pytest_args`             |
| `pytest_add_cli_args` (3.x)         | `pytest_args`                                                    |
| `backup` (2.x)                      | n/a — fermut uses per-worker mirrors (see `isolation`)           |
| `dict_synonyms` (2.x)               | n/a — see *What doesn't translate*                                |
| `do_not_mutate` (3.x)               | `exclude` (patterns re-rooted under a single `source_root`)               |
| `do_not_mutate_patterns` (3.x)      | `ignore_patterns`                                                |
| `only_mutate` (3.x)                 | `include` (same globs)                                           |
| `also_copy`                         | n/a — worker mirror copies the source tree by default            |
| `pre_mutation` (2.x)                | n/a — see *What doesn't translate*                                |
| `post_mutation` (2.x)               | n/a — see *What doesn't translate*                                |
| `use_coverage` (2.x) / `--use-coverage` | `coverage = ".coverage"` + `--coverage` (or `coverage.json`) |
| `mutate_only_covered_lines` (3.x)   | `coverage = ".coverage"` (or a manual `coverage.json` export)   |
| `simple_output` (2.x)               | `--format json` (machine) or default human                       |
| `type_check_command` (3.x)          | replaced by built-in `ty` filter (on by default)                 |
| `process_isolation` (3.10)          | n/a — fermut forks from a pytest template by default ([schemata](../reference/cli/run-schemata.md)); `--no-schemata` spawns |

A side-by-side example:

=== "mutmut 2.x"

    ```toml
    # pyproject.toml
    [tool.mutmut]
    paths_to_mutate = "src/"
    tests_dir = "tests/"
    runner = "python -m pytest -x -q"
    use_coverage = true
    ```

=== "mutmut 3.10"

    ```toml
    # pyproject.toml
    [tool.mutmut]
    source_paths = ["src/"]
    pytest_add_cli_args_test_selection = ["tests/"]
    pytest_add_cli_args = ["-x", "-q"]
    mutate_only_covered_lines = true
    ```

=== "fermut"

    ```toml
    # pyproject.toml
    [tool.fermut]
    source_root = "src/"
    tests = "tests/"
    runner = "pytest"        # 2.x only: translated from `runner`; 3.x emits no runner key
    pytest_args = ["-x", "-q"]
    coverage = ".coverage"   # or "coverage.json" for a manual JSON export
    ```

## CLI

| mutmut                              | fermut                                          |
|-------------------------------------|-------------------------------------------------|
| `mutmut run`                        | `fermut run src/ --tests tests/`                |
| `mutmut run <name\|glob>`           | `fermut run --mutant <id\|glob>`; for a whole file, `fermut run src/billing.py` |
| `mutmut results`                    | `fermut results` (reads `.fermut/last.json`, written by every `run`) |
| `mutmut show <name>`                | `fermut show <id>`                              |
| `mutmut browse` (3.x)               | `fermut show` (list, then `fermut show N`), or `fermut dashboard` |
| `mutmut apply <name>` (3.x)         | `fermut show <id> --apply`                      |
| `mutmut tests-for-mutant <name>` (3.x) | `fermut explain <id>` (lists the covering tests) |
| `mutmut print-time-estimates` (3.x) | `fermut list --estimate` (one total for all mutants; needs a fermut release newer than 0.11.0) |
| `mutmut export-cicd-stats` (3.x)    | `fermut run --json out.json`, then read `.summary` ([CI stats](#ci-stats)) |
| `mutmut run --max-children N` (3.x) | `fermut run --jobs N`                           |
| `mutmut badge` (3.x)                | [`fermut badge`](../reference/cli/badge.md) (Shields endpoint JSON) |
| `mutmut html` (2.x)                 | `fermut run --html out.html`                    |
| `mutmut junitxml` (2.x)             | `fermut run --junit out.xml`                    |
| `mutmut run --paths-to-mutate src/` (2.x) | `fermut run src/`                         |
| `mutmut run --use-coverage` (2.x)   | `fermut run --coverage .coverage` (or a manual `--coverage coverage.json`) |
| (no equivalent)                     | `fermut run --diff-only main`                   |
| (no equivalent)                     | `fermut run --shard 1/4` (CI matrix parallelism) |
| (no equivalent)                     | `fermut pr-comment` (sticky PR comment)         |

### CI stats

mutmut 3 gates read `mutants/mutmut-cicd-stats.json`. fermut's
`--json` report has the counts under `summary`. Its `skipped` includes the
mutants no test covers, which mutmut counts apart as `no_tests`:

| `mutmut-cicd-stats.json` | fermut `summary`                                  |
|--------------------------|---------------------------------------------------|
| `killed`                 | `killed`                                          |
| `survived`               | `survived`                                        |
| `total`                  | `total`                                           |
| `timeout`                | `timed_out`                                       |
| `no_tests`               | `skipped_by_filter.coverage` (no test covers the line) |
| `skipped`                | `skipped` minus `skipped_by_filter.coverage`, plus `equivalent` |
| `suspicious`, `segfault` | `errored`                                         |
| `check_was_interrupted_by_user` | — (an interrupted run writes no report)    |

To keep an existing gate script unchanged, write a file in mutmut's shape:

```sh
fermut run --json out.json
jq '.summary | {killed, survived, total, timeout: .timed_out,
  no_tests: (.skipped_by_filter.coverage // 0),
  skipped: (.skipped - (.skipped_by_filter.coverage // 0) + .equivalent),
  suspicious: .errored, segfault: 0, check_was_interrupted_by_user: 0}' \
  out.json > mutmut-cicd-stats.json
```

Simpler: gate on fermut's own exit code with `--fail-under`.

`fermut migrate mutmut` lists every line in your workflows, `tox.ini`,
`noxfile.py`, `Makefile`, `.pre-commit-config.yaml`, `.gitlab-ci.yml`
and `.gitignore` that still calls mutmut, with its fermut translation.
It reports them and leaves the files alone.

## Operators

mutmut turns operator groups off by type (`disable_mutation_types` in
3.x, `--disable-mutation-types` / `--enable-mutation-types` in 2.x).
fermut's operators are kebab-case names that match what shows up in reports
and inline markers. Mapping for the operators with a direct analogue:

| mutmut concept                  | fermut operator      |
|---------------------------------|----------------------|
| arithmetic operator swap        | `arith-op-swap`      |
| comparison operator swap        | `compare-op-swap` (`==`, `is`, `in`); ordering compares get `boundary-shift`, `ror-equality`, `ror-const` under the default `minimal` [profile](../reference/operators/profiles.md), `compare-op-swap` under `--operators classic` |
| boundary `< / <=` swap          | `boundary-shift`     |
| boolean `and / or` swap         | `bool-op-swap` (an `and` / `or` used as a value); in a condition, `bool-operand-drop` + `bool-const` under `minimal` |
| unary operator swap             | `unary-op-swap`      |
| augmented-assignment swap       | `aug-assign-swap`    |
| constant replacement            | `constant-replace`   |
| number increment/decrement      | `number-shift` (direct mutmut analogue: `N` → `N±1`) |
| number → 0                      | `number-to-zero` (fermut-only; not produced by mutmut. Often noisy; consider `--skip-ops number-to-zero` after migration if it dominates survivors) |
| string → empty                  | `string-to-empty`    |
| `return x` → `return None`      | `return-value-to-none` |
| `break` ↔ `continue`            | `break-continue-swap` |
| decorator drop                  | `remove-decorator`   |

The full fermut catalogue (30 stable, more experimental) lives in
**[Operators → Stable](../reference/operators/stable.md)**. Use
`--ops` / `--skip-ops` with names, e.g.
`fermut run --skip-ops string-to-empty,number-to-zero`.

## What doesn't translate

mutmut features without a fermut equivalent today:

- **`pre_mutation` / `post_mutation` hooks (2.x).** fermut has no
  per-mutant hooks: mutants run as forks of one warm process, side by side.
  To skip mutants, use `ignore_patterns` or `[[overrides]]`. Coverage picks
  each mutant's tests. To reset state, use an autouse fixture. To add
  mutations, write a [custom operator](custom-operators.md).
- **`timeout_multiplier` / `timeout_constant` (3.x).** Different formula
  (see [Why the scores differ](#why-the-scores-differ)); the migrator
  notes them and leaves fermut's default `timeout_factor`.
- **`max_stack_depth` (3.x).** fermut picks tests per mutated line from
  coverage, not by call depth. `debug` and `use_setproctitle` are
  mutmut process settings; drop them.
- **`dict_synonyms` (2.x).** mutmut rewrites variable references
  using a configured alias table. fermut doesn't — names are matched
  syntactically.
- **In-place file edits + backup (2.x).** mutmut 2 edits source files and
  restores from a backup; mutmut 3 writes mutated copies into `mutants/`.
  fermut runs each worker against its own
  mirror of the source tree (reflink/clonefile when supported, copy
  otherwise) — so there's nothing to back up and tests can't
  accidentally see a mutated tree from a peer worker. See `isolation`
  in **[Configuration](../reference/configuration.md)**.

## Worked example: werkzeug

[werkzeug](https://github.com/pallets/werkzeug) 3.1.8 has 21.5k lines of source
and 10.2k lines of tests. The project doesn't use mutmut itself: the "before"
config is the one fermut's benchmark harness runs mutmut 3.8.1 with.

**Before:**

```ini
# setup.cfg
[mutmut]
source_paths = src/werkzeug
pytest_add_cli_args_test_selection = tests
pytest_add_cli_args =
    --deselect=tests/test_serving.py
    --deselect
    tests/test_debug.py::TestDebugHelpers::test_debug_dump
    --deselect
    tests/test_datastructures.py::TestFileStorage::test_bytes_proper_sentinel[data0]
    --deselect
    tests/test_datastructures.py::TestFileStorage::test_bytes_proper_sentinel[data1]
    --deselect
    tests/test_local.py::test_proxy_wrapped
```

**After:** `fermut migrate mutmut --pyproject` translates every key and carries
all five deselects into `pytest_args`. Four of them can then go. Those tests
inspect frames and wrapped callables, which mutmut's trampolines change; they
pass under fermut. `test_serving.py` stays out for both tools, because its live
reloader servers hang.

```toml
# pyproject.toml, after removing the four
[tool.fermut]
source_root = "src/werkzeug"
tests = "tests"
pytest_args = ["--deselect=tests/test_serving.py"]
```

```sh
fermut coverage
fermut run
```

Up to version 0.11.0, `fermut coverage` doesn't read `pytest_args` from the
config: pass `--pytest-arg=--deselect=tests/test_serving.py` there too.

**Results** on one Apple M4 Max (14 cores), 2026-11-12, fermut v0.7.0:

|                               | mutmut 3.8.1  | fermut                       |
|-------------------------------|---------------|------------------------------|
| First run (two runs)          | ~163s / ~161s | ~157s / ~161s, coverage included |
| Re-run, nothing changed       | ~12s          | ~1.5s                        |
| First run, 4 CI shards (wall) | no sharding   | ~55s                         |
| Mutants scored                | 10511         | 7982                         |
| Score                         | 68.0          | 71.2                         |

- **The first run isn't faster.** The gain is in re-runs and sharding.
- **The 3.2-point rise is not better testing.** The tests are the same; the two
  tools score [different mutants](#why-the-scores-differ).

Setup and more repos, including several where mutmut scores higher, are in
[Benchmarks](../reference/benchmarks.md#a-mutmut-scale-repo-werkzeug).

### The CI job

For a project with `src/` and `tests/`:

```yaml
# .github/workflows/mutation.yml, before
- run: pip install mutmut
- run: mutmut run
- run: mutmut results
```

```yaml
# .github/workflows/fermut.yml, after
- run: uv tool install fermut
# `fermut coverage` writes the .coverage database fermut reads directly.
# Or, manually: COVERAGE_CORE=ctrace pytest --cov=src --cov-context=test && coverage json -o
# coverage.json --show-contexts  (then set coverage = "coverage.json").
- run: fermut coverage
- run: |
    fermut run src/ --tests tests/ \
      --diff-only origin/${{ github.base_ref }} \
      --markdown fermut-report.md
- if: always() && hashFiles('fermut-report.md') != ''
  env:
    GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}
  run: fermut pr-comment --markdown fermut-report.md
```

Two things came along for free: `--diff-only` (no mutmut equivalent)
and the sticky PR comment. The full workflow template is in
**[CI recipes → GitHub Actions](integrations.md#github-actions)**.

### Replacing a mutmut nightly

A nightly `mutmut run` over the whole tree maps to a full fermut sweep.
Three things decide how long it takes:

- **Keep the verdict cache between nights.** mutmut keeps its results in
  `mutants/`; fermut keeps them in `.fermut/cache.json`. CI runners start
  empty, so persist it, or every night runs cold. The packaged
  [`sweep` + `trend` actions](github-action.md#sharded-full-sweep) cache
  verdicts, coverage and history for you; for a hand-written job, see the
  [nightly recipe](integrations.md#pr-gate-nightly).
- **Shard it.** `--shard i/n` splits mutants across a CI matrix with no
  coordination, and `fermut merge` combines the reports and refuses a
  missing shard. mutmut has no equivalent.
- **Start with the default operators.** With `--parity` (the opt-in
  `parity:*` operators on top of the defaults) fermut covers ~99% of the
  lines mutmut mutates ([parity](../reference/parity.md)); the defaults
  alone cover somewhat less. `--experimental` adds operators mutmut
  doesn't have, so it's more work, not a like-for-like replacement. Add
  it once the default run is green.

Reset your score thresholds from fermut's first full run rather than
carrying mutmut's over: the two scores count different things (below).

## Running both side by side

### Why the scores differ

Both tools count a timeout as detected, but they score different mutants:

| Difference | mutmut 3.x | fermut |
|---|---|---|
| Mutants no test reaches | counted as undetected (`no tests`): score is `(killed + timeout) / (total − skipped)` | skipped by the coverage filter and left out of the score |
| Mutants that don't type-check | tested, unless you set `type_check_command` | skipped by the built-in `ty` filter (on by default) |
| Provably equivalent survivors | counted as survivors | marked `equivalent` and left out of the score ([Equivalent mutants](equivalent-mutants.md)) |
| Operators | its own set | a different default set; `--parity` adds operators that cover ~99% of the lines mutmut mutates ([parity](../reference/parity.md)) |
| Timeout per mutant | (the covering tests' time + `timeout_constant`) × `timeout_multiplier` (default 15) | `3 × baseline + 5 s` (capped at an explicit `--timeout`) ([Timeout budgets](../reference/cli/run.md#timeout-budgets)) |

So on a project with untested code, fermut's score is usually higher than
mutmut's on the same tests. The formula is in
[The mutation score](../concepts/mutation-testing.md#the-mutation-score).

### When the verdicts disagree

Ids don't map between the tools, so match mutants by file, line and edit.

**mutmut kills it, fermut lets it survive:**

1. `fermut explain <id>` lists the tests coverage selected for the
   mutant. If the test that kills it under mutmut isn't there, run
   `fermut coverage` and re-run: the coverage DB was older than the tests.
2. Re-run that mutant with `--no-coverage`, so every test runs. If it's
   killed now, coverage missed a test that reaches the line: please
   report it.
3. If mutmut timed out on it, compare timeouts: fermut's budget is sized
   from the baseline, so a slow-but-correct mutant can finish under
   fermut. `--timeout-factor 0` uses the flat `--timeout`.

**fermut kills it, mutmut lets it survive (or reports `no tests`):**
check the `killer` test in fermut's JSON report. mutmut picks tests per
function; fermut picks them per line from coverage, and the two can
differ. A kill fermut can't reproduce with no mutant applied is reported
as an [`error`](../reference/troubleshooting/errored-outcomes.md), not a
kill, so a `killed` verdict did fail because of the mutant.

## Where next

- **[Rolling out to a team](projects.md)** — the gradual-rollout
  playbook applies cleanly after migration.
- **[Filters](filters.md)** — `--diff-only`, `--coverage`,
  `--sample`, and the inline ignore markers in one place.
- **[Landscape](../concepts/landscape.md)** — the honest
  feature-by-feature comparison.
