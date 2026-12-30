# Configuration reference

fermut reads its persistent config from one of two files:

1. **`fermut.toml`**: a standalone file. Preferred.
2. **`pyproject.toml`** with a `[tool.fermut]` table. Useful when you
   already maintain a `pyproject.toml` and want to avoid a second file.

The nearest directory wins: see [Discovery](#discovery).

Precedence is **CLI args > env vars > config file > built-in defaults**.
Only a few env vars feed the merge today (`FERMUT_ISOLATION` is the
main one — see [Environment variables](environment-variables.md)),
but the layering is consistent.

Each list (`ops`, `skip_ops`) merges independently — a CLI `--ops`
overrides the file's `ops` but leaves the file's `skip_ops` intact,
and vice versa. `pytest_args` does **not** merge: when CLI passes
any `--pytest-arg`, the full CLI list replaces the file's list.
`include` and `exclude` follow the same replace rule (CLI `--include` /
`--exclude` replaces the file's list when set).

Paths in the config file resolve **relative to the config file's
directory**, not the cwd. Unknown keys are rejected (typos surface
early).

Generate a starter config with [`fermut init`](cli/init.md).

## Schema

All keys are optional. Defaults match the CLI defaults. Types follow
TOML primitives: `string`, `bool`, `int`, `float`, `array<string>`.

| Key                | Type            | Default                                        | Effect                                                                                          |
|--------------------|-----------------|------------------------------------------------|-------------------------------------------------------------------------------------------------|
| `source_root`      | `string` or `array<string>` (paths) | cwd or `path` argument      | Python source root, or [several](#several-source-roots).                                         |
| `tests`            | `string` or `array<string>` (paths) | `<source_root>/tests`       | Test directory, or [several](#several-tests-paths). A file `source_root` looks beside the file; if that `tests/` is missing, the project root's `tests/` is used. |
| `jobs`             | `int`           | logical CPU count                               | Parallel workers (one mutant per worker at a time).                                              |
| `timeout`          | `int` (s)       | `30`                                            | Per-mutant test timeout.                                                                          |
| `runner`           | `string`        | `"pytest"`                                      | `"pytest"`, `"rstest"` (pytest-compatible drop-in), or `"unittest"`.                              |
| `coverage_runner`  | `string`        | `"auto"`                                        | What `fermut coverage` measures with: `"auto"` (rstest when the venv has it and its pytest is 9 or newer, else pytest), `"pytest"` or `"rstest"`. Independent of `runner`. CLI `--runner`. |
| `unittest_pattern` | `string` (glob) | `"test*.py"`                                    | File glob passed to `python -m unittest discover -p` (the `unittest` runner only). Set e.g. `"*_test.py"` for that naming convention. Ignored by pytest/rstest. |
| `unittest_top_level` | `string` (path) | the tests dir                               | `-t` for `python -m unittest discover` (the `unittest` runner only): the directory test modules import from. Set `"."` for a tests package with relative imports (`from . import helper`). Relative to the config file. |
| `unittest_cwd`     | `string` (path) | project root                                    | Working directory of the `unittest` runner, for tests that open files relative to it (e.g. `"Tests"`). Relative to the config file. |
| `python`           | `string` (path) | auto-discover                                   | Interpreter or virtualenv dir to run the tests with (`<python> -m pytest` or `-m unittest`; rstest uses the `rstest` binary beside it). CLI `--python`. See [Choosing the interpreter](cli/run.md#python-interpreter). |
| `ty_filter`        | `bool`          | `true`                                          | Enable the ty pre-filter.                                                                         |
| `ruff_filter`      | `bool`          | `false`                                         | Enable the ruff lint pre-filter.                                                                  |
| `tce`              | `bool`          | `false`                                         | Enable the TCE (bytecode-equivalence) pre-filter: drop mutants that `compile()` to a byte-identical code object. CLI `--tce`. |
| `experimental`     | `bool`          | `false`                                         | Include experimental operators.                                                                   |
| `mutate_migrations` | `bool`         | `false`                                         | Mutate Django `migrations/0001_*.py` and Alembic `versions/*.py` too. Skipped by default (`migrations` in the summary). |
| `parity`           | `bool`          | `false`                                         | Include parity operators — for cross-tool comparison only (very noisy), never normal scoring. CLI `--parity`. See [Parity operators](operators/parity.md). |
| `operators`        | `string`        | `"minimal"`                                     | Compare / `and`-`or` operator set: `minimal`, `classic` (before 0.7: `default`), or `full`. CLI `--operators`. See [Operator profiles](operators/profiles.md). |
| `ops`              | `array<string>` | (all)                                           | Allowlist operator names. See [Operators](operators/index.md).                                          |
| `skip_ops`         | `array<string>` | `[]`                                            | Denylist operator names. Wins over `ops`.                                                          |
| `diff_only`        | `string`        | none                                            | Restrict to lines changed vs base ref. Falls back to `origin/<ref>` when `<ref>` doesn't exist locally (CI PR checkouts). Can't be combined with `since`; a CLI `--since` replaces it. |
| `since`            | `string`        | none                                            | Restrict to lines touched since commit or date. Can't be combined with `diff_only`; a CLI `--diff-only` replaces it. |
| `coverage`         | `string` (path) | auto-discovered `.coverage`                     | Path to a per-test-context coverage database. Enables coverage-based test selection. fermut sniffs the format — a coverage.py `.coverage` SQLite DB (e.g. `".coverage"`) or a legacy `coverage.json` export both work. When unset, fermut auto-discovers a `.coverage` SQLite DB at the project root; `--no-coverage` disables selection entirely. |
| `hypothesis_seed`  | `int`           | none                                            | Pin Hypothesis seed across mutants (passes `--hypothesis-seed=<N>` to pytest). Ignored with a warning when `hypothesis` isn't importable. `init` writes it only when Hypothesis is a declared dependency. |
| `pytest_args`      | `array<string>` | `[]`                                            | Extra args forwarded to pytest, by `fermut coverage` too (except `--no-cov`; 0.11.0 and older ignore the key there). Ignored by the unittest runner.                                    |
| `cache`            | `bool`          | `true`                                          | Enable the per-mutant result cache. **Critical for fast iteration.**                              |
| `cache_path`       | `string` (path) | `<project root>/.fermut/cache.json`             | Custom cache file location.                                                                       |
| `cache_audit_rate` | `float` (0–1)   | `0.05`                                          | Fraction of killer-keyed cache hits re-run against their killing test each run (at least one when any occur), and a fifth of that share of full hits re-run in full (no minimum). `0` disables. See [Caching](../concepts/caching.md#killed-verdicts-keyed-on-the-killing-test). |
| `history`          | `bool`          | `true`                                          | Append a summary entry to the history log on every run.                                            |
| `history_path`     | `string` (path) | `<project root>/.fermut/history.jsonl`          | Custom history log location. Project root = nearest ancestor of `source_root` with a project marker (see [Projects](../concepts/projects.md)). |
| `sample`           | `float`         | `1.0`                                           | Test only this fraction of mutants (0.0–1.0), deterministic per `sample_seed` at any checkout path. |
| `sample_seed`      | `int`           | `0`                                             | Seed for `sample` selection.                                                                       |
| `shard`            | `string`        | none                                            | `"i/n"` — process only the i-th of n disjoint slices. Both 1-based.                                |
| `isolation`        | `string`        | `"auto"`                                        | `"auto" \| "copy" \| "hardlink" \| "reflink"`. See [Isolation modes](cli/run-isolation.md#isolation-modes).      |
| `include`          | `array<string>` | `[]`                                            | Mutate only files matching one of these globs, written relative to `source_root` or to the project root. A directory covers everything below it. `exclude` still applies. Empty = all files. Also limits files named on the command line. Example: `["src/api/**"]`. CLI `--include` (when passed at least once) replaces this list. mutmut 3's `only_mutate`. Needs a fermut release newer than 0.11.0. |
| `exclude`          | `array<string>` | `[]`                                            | Glob patterns excluding files/directories from mutation collection. Patterns may be written relative to `source_root` or to the project root (`src/...`); both match. Examples: `"tests/integration/**"`, `"vendor/**"`. CLI `--exclude` (when passed at least once) replaces this list. |
| `ignore_patterns`  | `array<string>` | `[]`                                            | Regexes matched against each source line; every mutant on a matching line is dropped, as if the line carried `# fermut: ignore`. Keyed on line text, so it survives edits elsewhere in the file. Example: `["log\\.debug\\(", "^\\s*raise NotImplementedError"]`. mutmut 3's `do_not_mutate_patterns`. File only — no CLI flag. |
| `equiv_detect`     | `bool`          | `true`                                          | Run the equivalent-mutant detector on survivors. When `true`, AST-pattern + CPython-bytecode checks promote provably-equivalent survivors to `equivalent` and drop them from the score denominator. Set `false` (or `--no-equiv-detect`) to see the raw `SURVIVED` set. |
| `cache_scope`      | `string`        | `"coverage"`                                    | Cache-key granularity. `"coverage"` hashes the functions and methods each mutant's covering tests ran (any file) plus every file's import-time code, so an edit re-runs only the mutants whose tests run it; `"file"` without a coverage DB. `"file"` hashes the mutant's whole file — any edit there invalidates every mutant in it, edits elsewhere none. `"scope"` hashes the file prelude plus the enclosing top-level def/class; stale verdicts are possible when a test for one function exercises another. See [Caching](../concepts/caching.md). |
| `fail_under`       | `float`         | none                                            | Minimum passing mutation score in percent (`0.0`–`100.0`, inclusive). Run exits non-zero when the final score is below the threshold; a score exactly equal passes. Without it, any survivor exits 1. Invalid range is rejected at config load. CLI `--fail-under` overrides. |
| `stryker_thresholds` | `table`       | `{ high = 80, low = 60 }`                       | Score bands the viewer of a `--stryker` report colours by: green at `high` and above, red below `low`. A key left out keeps its default; needs `low <= high <= 100`. Display only, not a gate (that's `fail_under`). Read by `fermut run` and `fermut merge`. File only — no CLI flag. |
| `verify_baseline`  | `bool`          | `true`                                          | Run the unmutated test suite once before mutating and abort if it isn't green. A failing/erroring suite makes every covered mutant exit non-zero (counted "killed"), inflating the score toward 100%. Set `false` (or `--no-verify-baseline`) to skip — only when an earlier step fails on a failing test; `fermut coverage` exits 0 even then. Costs one full-suite run up front. |
| `private_home`     | `bool`          | `true`                                          | Run every test process with a private, empty `HOME` (and `XDG_*` dirs) per worker and per schemata fork, so tests writing under `~` don't race across workers or touch your home. Set `false` (or `--no-private-home`) when the suite needs real home state (`~/.gitconfig`, credentials, caches). |
| `keep_output`      | `bool`          | `false`                                         | Keep the tail of each killing test's failure and of each errored run's output in the JSON report (`--keep-output`). Test output can hold secrets; never cached. |
| `baseline_timeout` | `int`           | `300`                                           | Wall-clock cap (seconds) for the baseline run. Separate from `timeout` (which bounds a single mutant's coverage-selected subset) because the baseline runs the whole suite. A suite exceeding it is killed and the run aborts. CLI `--baseline-timeout` overrides. |
| `smart_order`      | `bool`          | `true`                                          | Run the most likely killer first so pytest's `-x` short-circuits sooner: the cold-start breadth prior (most targeted coverage-selected test — fewest of the mutated file's lines) sets the order, then a historically-killing test (per `(file, operator)`, learned into `.fermut/kill-order.json`) is lifted ahead of it. Advisory — only permutes the selected set, so it never moves the mutation score (it can flip `killed`↔`timed_out`, but both count as detected and no `survived` is created or removed), only speed. Stays on under a `timeout`, where killer-first ordering helps most. CLI `--no-smart-order` / `--smart-order` override. See [Smart test ordering](cli/run.md#smart-test-ordering). |
| `pytest_plugin`    | `bool`          | `true`                                          | Load fermut's result reporter plugin (`-p _fermut_reporter`, injected via `PYTHONPATH`) into per-mutant pytest/rstest runs, so fermut knows the killing test and whether a mutant broke an import (exit 4) without parsing output. The exit code still decides other verdicts; with no result fermut falls back to exit codes and output parsing. CLI `--no-pytest-plugin` overrides. See [Result reporter plugin](cli/run.md#result-reporter-plugin). |
| `schemata`         | `bool`          | unset (on where supported)                      | Fork a pytest process that already imported and collected the suite for each mutant instead of starting a fresh one. On by default with the pytest and rstest runners on Unix, opt-in (`true`) with unittest; `false` turns it off, `true` makes an unsupported runner or platform an error. CLI `--no-schemata` / `--schemata`. See [Schemata](cli/run-schemata.md). |
| `kill_order_path`  | `path`          | `<project root>/.fermut/kill-order.json`        | Location of the advisory smart-ordering sidecar. Relative paths resolve against the config file's directory. Advisory — losing or relocating it only costs a slow run. |
| `max_time`         | `int`           | unset (whole catalogue)                         | Wall-clock ceiling (seconds) on the testing phase. Mutants are evaluated highest-value first (covered before uncovered); once the deadline passes, mutants that would still have run are recorded as `skipped`/`time-budget` and excluded from the score (shard- and coverage-skipped mutants keep those filters). Bounds the testing phase only — not baseline, generation, or the `ty` pre-filter. CLI `--max-time` overrides. See [Time-boxed runs](cli/run.md#time-boxed-runs-max-time). |
| `timeout_factor`   | `float`         | `3.0` (`0` = flat `timeout`)                    | Per-mutant timeout of `timeout_factor × baseline wall + 5 s`, capped at `timeout` when set (flag or config), else at `baseline_timeout`. At least 2, or 0 to turn it off. Needs the baseline run, or with it skipped `--baseline-secs` / `FERMUT_BASELINE_SECS` (which `pytest --fermut` sets). CLI `--timeout-factor` overrides. See [Timeout budgets](cli/run.md#timeout-budgets). |
| `max_memory`       | `string`        | auto                                            | Per-mutant memory cap, e.g. `"4G"`, `"512M"`; `"0"` = off. Unset = 4 × the baseline's peak memory, at least 2 GiB; off when no baseline ran. Linux, macOS and Windows. CLI `--max-memory` / `--no-max-memory` override. See [Memory cap](cli/run.md#memory-cap). |
| `custom_ops`       | `table`         | `{}`                                            | Your own operators, `name = "module:function"`. Names are lowercase letters, digits and `-`. See [Custom operators](../guides/custom-operators.md). File only — no CLI flag. Needs a fermut release newer than 0.11.0. |
| `overrides`        | `array<table>`  | `[]`                                            | Per-path `operators` / `ops` / `skip_ops`. See [Per-path overrides](#per-path-overrides). |

## Examples

### Standalone `fermut.toml`

```toml
source_root = "src"
tests = "tests"
jobs = 4
timeout = 30
ty_filter = true
experimental = false
ops = ["arith-op-swap", "compare-op-swap", "boundary-shift", "ror-equality", "ror-const", "return-value-to-none"]
skip_ops = ["number-shift"]
diff_only = "main"
coverage = ".coverage"
isolation = "auto"
hypothesis_seed = 12345
fail_under = 80.0
```

### CI gate with score floor

`fail_under` turns the mutation score into a hard CI gate. Combine
with `diff_only` so the gate evaluates the PR's changed lines, not
the whole codebase:

```toml
# fermut.toml — fail the PR build when the mutation score on changed
# lines drops below 75%.
source_root = "src"
tests = "tests"
diff_only = "main"
coverage = ".coverage"
fail_under = 75.0
```

Score exactly equal to the threshold passes. To gate on regression
against the prior run instead of an absolute floor, use
`--fail-on-regression` on `fermut run`; the two gates compose.

### `pyproject.toml`

```toml
[tool.fermut]
ops = ["arith-op-swap", "compare-op-swap", "boundary-shift", "ror-equality", "ror-const"]
diff_only = "main"
coverage = ".coverage"
```

### Several source roots

```toml
source_root = ["src", "lib"]
tests = "tests"
```

One run mutates every root and gives one score, report and cache. On the
command line, `fermut run src lib` does the same and replaces the config's
list. Needs a fermut release newer than 0.11.0.

- Each root must exist, and a root inside another one is dropped.
- `include`, `exclude` and `[[overrides]]` globs match relative to any of the roots or
  to the project root.
- Without `tests`, fermut looks for `tests/` in the nearest directory that
  holds all the roots, usually the project root.
- `fermut coverage` measures that whole directory, so the coverage report
  also lists files outside the roots. They aren't mutated.

### Several tests paths

```toml
tests = ["tests", "integration"]
```

Mutants run against all of them, and an edit under any of them counts as a
test change for the cache and for coverage. On the command line, repeat
`--tests`; that replaces the config's list. Needs a fermut release newer than
0.11.0.

- Each path (a directory or a file) must exist and lie inside the source's
  project, which needs a marker such as `pyproject.toml`. A path inside
  another one is dropped.
- `runner = "unittest"` takes one path: `unittest discover` has one start
  directory.
- `fermut autofix` reads style samples and picks its target file from the first path;
  pass `--tests` for another.

### Per-path overrides

Give a subtree its own operator settings in one run with `[[overrides]]`
(`[[tool.fermut.overrides]]` in `pyproject.toml`):

```toml
operators = "full"

[[overrides]]
paths = ["src/legacy/**", "src/generated/**"]
operators = "minimal"
skip_ops = ["number-shift"]
```

- `paths` (required): globs, written like `exclude` — relative to the
  project root or to `source_root`.
- `operators`, `ops`, `skip_ops`: replace the global value for matching
  files. A key left out keeps the global value. No other keys are accepted.
- The first entry whose `paths` match a file decides it; later entries are
  not merged in.
- A CLI flag (`--operators`, `--ops`, `--skip-ops`) beats every entry for
  its key.
- Overrides are part of the config hash, so adding one shows in `trend` as
  a config change, not a score move.

### Per-profile starter configs

Each `fermut init --profile <name>` writes one of these (header comment
elided):

=== "pr-gate"

    ```toml
    source_root = "src"
    tests = "tests"
    runner = "pytest"
    ty_filter = true
    timeout = 15
    coverage = ".coverage"
    diff_only = "main"
    hypothesis_seed = 12345   # only when Hypothesis is a dependency
    ops = ["arith-op-swap", "compare-op-swap", "boundary-shift", "ror-equality", "ror-const", "bool-op-swap", "bool-operand-drop", "bool-const", "return-value-to-none"]
    ```

=== "nightly"

    ```toml
    source_root = "src"
    tests = "tests"
    runner = "pytest"
    ty_filter = true
    timeout = 60
    experimental = true
    ```

=== "local"

    ```toml
    source_root = "src"
    tests = "tests"
    runner = "pytest"
    ty_filter = true
    timeout = 15
    sample = 0.25
    sample_seed = 0
    ```

=== "library"

    ```toml
    source_root = "src"
    tests = "tests"
    runner = "pytest"
    ty_filter = true
    timeout = 30
    coverage = ".coverage"  # only when coverage is detected in the project
    experimental = false
    hypothesis_seed = 12345   # only when Hypothesis is a dependency
    ```

## Discovery

fermut walks up from the source-root path, nearest directory first. In each
directory it checks `fermut.toml` first, then a `pyproject.toml` that has a
`[tool.fermut]` table. The first match wins. A `pyproject.toml` without
`[tool.fermut]` is skipped and the walk continues. So a nearer `pyproject.toml
[tool.fermut]` beats a `fermut.toml` further up, and within one directory
`fermut.toml` wins.

Set `FERMUT_NO_CONFIG=1` to skip discovery entirely.

`--config <file>` names the config file outright and skips discovery, also
when `FERMUT_NO_CONFIG` is set:

```sh
fermut run --config ci/fermut-nightly.toml
```

- The file can have any name and uses the same keys as `fermut.toml`. A file
  called `pyproject.toml` must have a `[tool.fermut]` table.
- It replaces the discovered config; the two aren't merged.
- Paths in it are relative to the file's own directory, so
  `ci/fermut-nightly.toml` writes `source_root = "../src"`. Globs (`include`,
  `exclude`, `[[overrides]]`) also match from the project root, as usual.
- Every command takes it. A missing or invalid file exits `3`. Only
  [`migrate`](cli/migrate.md) differs: there `--config` is the mutmut or
  cosmic-ray file to translate.
- Pass the same file to `fermut coverage`, `list` and `run`, or they work from
  different settings.
