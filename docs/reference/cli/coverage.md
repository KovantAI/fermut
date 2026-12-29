# `fermut coverage`

Generate or refresh the `.coverage` database that drives per-mutant
test selection — the one command to run after you touch your tests, so
you don't have to remember the pytest-cov incantation.

```sh
fermut coverage [PATH] [--source <dir>] [--tests <dir>] [--full] \
    [--output <path>] [--runner <auto|pytest|rstest>] [--python <path>] [--pytest-arg <arg>] [--subprocess]
```

With no `.coverage` yet, runs the full suite under coverage. With one
present, re-runs **only what changed since it was written**: changed test
files, plus every test whose recorded coverage touches a changed or deleted
source file. It purges those stale contexts first and appends the fresh
data, so adding a test costs that file's runtime, not a full sweep. Deleted
source files are pruned from the DB. A `.coverage` without fermut's
fingerprint sidecar (e.g. from a bare `pytest --cov` run) triggers a full
rebuild. fermut reads the
`.coverage` SQLite directly — there is no `coverage json` export step.

| Flag                 | Default                                  | Effect                                                                                          |
|----------------------|------------------------------------------|-------------------------------------------------------------------------------------------------|
| `PATH`               | `.`                                      | Where to start project-root discovery (same walk as `run`).                                     |
| `--source <dir>`     | configured `source_root`, else project root | Measured source root (`--cov=<this>`). For a `.py` file, the directory that holds it. With [several](../configuration.md#several-source-roots) configured, the directory that holds them all.                                                     |
| `--tests <dir>`      | configured `tests`, else `<source>/tests` | Tests location. Repeat for [several](../configuration.md#several-tests-paths).                  |
| `--full`             | off                                      | Re-run the full suite even when an up-to-date `.coverage` exists.                               |
| `--output <path>`    | `<project>/.coverage`                    | Database output path.                                                                            |
| `--runner <tool>`    | `coverage_runner`, else `auto`           | What measures coverage. `auto`: rstest when the venv has the `rstest` binary and pytest 9+ (or `runner = "rstest"`), else pytest. rstest runs the full rebuild on its worker pool ([details](../../guides/coverage.md#faster-full-rebuilds-with-rstest)). |
| `--python <path>`    | auto-discover                            | Interpreter or virtualenv to run pytest with (`<python> -m pytest`) — coverage generation with no `pytest` on PATH. Same discovery as [`fermut run`](run.md#python-interpreter). |
| `--pytest-arg <arg>` | configured `pytest_args`, without `--no-cov` | Extra argument forwarded to pytest. Repeatable; replaces the configured list. Changing `pytest_args` in the config rebuilds the database. |
| `--subprocess`       | off                                      | Credit lines a test's child Python processes run to that test ([details](../../guides/coverage.md)). Slower runs on suites with many such tests. Kept by later refreshes until a `--full` rebuild without it. |

## Python 3.14

The pytest run gets `COVERAGE_CORE=ctrace` unless you set `COVERAGE_CORE`
yourself. From Python 3.14, coverage.py's default core (`sysmon`) can't
record per-test contexts and credits each line to the first test that ran
it. A `.coverage` built by an older fermut counts as stale, so the next
`fermut coverage`, or `fermut run` with auto-discovered coverage, rebuilds it.

## Import-time lines

Lines that run when a module is imported (module-level code, decorators,
class bodies, default arguments) execute while pytest collects the test
modules, before any test runs. A bare `pytest --cov --cov-context=test`
records them under the empty `""` context, which names no test, so their
mutants are skipped as uncovered. On more-itertools that is 512 mutants a
full sweep would score.

`fermut coverage` loads fermut's reporter plugin into the coverage run, which
records those lines under `<test module>|collect`. A mutant there runs the
whole test module that imported it. Python imports a module once, so only the
first test module to import a source file gets its import-time lines. fermut
therefore also selects every test module that runs any of that file's lines
at runtime. On more-itertools this scores 496 of the 512, each with the
same verdict a full sweep gives (443 killed, 53 survived). Selecting only the
first importer left 19 false survivors. The other 16 are on lines no test
context covers, and stay skipped.

A `.coverage` built by an older fermut (or a bare `pytest --cov`) is rebuilt
in full once to pick this up.

## Incremental correctness

`pytest --cov-append` *unions* coverage data per context. For a
brand-new test that's exactly right. For a **modified** test that now
executes fewer lines, the old line bits would linger and falsely mark a
line as covered — so before appending, `fermut coverage` deletes the
changed test files' contexts from the database, forcing their coverage
to be rebuilt from scratch.

Change detection is by file **content** hash — fermut stores each test
and source file's hash in a `.coverage`-adjacent sidecar
(`*.fermut-fingerprints.json`) and re-measures only when a hash differs. It deliberately does
**not** use modification time: a fresh CI checkout rewrites every
mtime, which would force a full re-measure every run; content hashing
is stable across checkouts. It acts at test-**file** granularity:
editing any test in a file re-measures that whole file.

Hashes miss one change: a parametrize id built from data (a glob of YAML
files, an enumerated list) moves while the test file stays the same. So
every incremental refresh also runs `pytest --collect-only` once, and
re-measures each test file that recorded an id pytest no longer collects.
Without that, a mutant the old id covered would select it, pytest would exit
4 (`not found`), and the mutant would score `error`. If collection fails, the
refresh warns and goes on without the check.

## Wiring it into `fermut run`

`fermut coverage` writes `.coverage` at the project root, where
`fermut run` **auto-discovers it** — so with the default output path you
can just run `fermut run` and it picks the database up, no flag or config
needed, and refreshes it when code or tests change. To be explicit, set it
in your config, which keeps that refresh:

```toml
coverage = ".coverage"
```

Passing `--coverage <path>` uses the file as it is: fermut warns when it is
stale instead of refreshing it. `--coverage` wins over the config key, which wins over the
auto-discovered `.coverage`. Use one of these if you write the database
somewhere other than the project root (via `--output`).

## Requirements

`pytest` and `pytest-cov` must be installed (`fermut doctor` checks
both). The command runs pytest from the same project root `fermut run`
uses: the nearest directory above the source with a `pyproject.toml`,
`setup.cfg`, `pytest.ini`, `tox.ini`, `setup.py` or `.git`. That holds
under a monorepo-root config too: each package's coverage runs from the
package and lands in its `.coverage`. Like `run`, it puts `<root>/src` and
`<root>` first on `PYTHONPATH`, so a package that isn't installed still
imports. Relative `--source` and `--tests` are relative to your working
directory. If pytest collects nothing (exit 5) or can't find a test path
(exit 4), the command fails instead of writing an empty database.

## See also

- **[Coverage guide](../../guides/coverage.md)** — why per-test
  selection matters and the manual pytest-cov recipe.
- **[`run`](run.md)** — the `--coverage` flag this feeds.
