# JSON output

Everything fermut writes for programs to read: the run report, and the JSON
from `next`, `explain`, `score`, `baseline` and the history log. Read these
instead of human output: stdout formatting for people can change in any
release. Under the [versioning policy](policies/versioning.md), a patch
release (`0.7.x`) only ever **adds**: optional fields, or a new `status`
value. Renaming, retyping or removing a field, or renaming or removing a
`status` value, waits for a `0.MINOR` release and is called out in the
changelog. Ignore fields and `status` values you don't know.

The run report, `next`, `score` and the history log have generated field
tables and JSON Schemas on [Output schemas](output-schemas.md).

Mutant paths are **absolute** in every JSON shape (`id`, `file`), so ids
from one checkout don't match another. For long-lived state, use the
project-relative `key` that `fermut next` and `fermut show --format ids`
print, not `id`. The run report's own `key` starts with the absolute path.

## Run report

Written by `fermut run --json <path>`, `fermut merge --json <path>`, and read
back by `next`, `explain`, `show` and `merge`.

Trimmed from a real run of `examples/sample` (checkout path shortened to
`/repo`):

```json
{
  "schema_version": 1,
  "summary": { "total": 207, "killed": 58, "survived": 17, "timed_out": 0,
               "skipped": 132, "equivalent": 0, "errored": 0,
               "mutation_score": 77.3, "scored": 75, "survivor_targets": 17 },
  "config_hash": "0386cc5f73a116a3…",
  "duration_ms": 10,
  "coverage_selection": true,
  "env": { "fermut_version": "0.12.0", "build": "5688c09b6d", "ruff": "0.17.8",
           "os": "macos", "arch": "aarch64", "command": ["fermut", "run"],
           "runner": "pytest", "python": "/repo/.venv/bin/python",
           "python_version": "3.13.13",
           "packages": { "coverage": "7.18.0", "pytest": "9.2.0", "pytest-cov": "7.1.0" } },
  "suppressions": ["`fermut.toml`: `fail_under` `90` → `80`"],
  "outcomes": [
    { "status": "survived",
      "mutant": { "id": "/repo/src/calculator.py@216:boundary-shift:<=-><",
                  "file": "/repo/src/calculator.py", "operator": "boundary-shift",
                  "range": [216, 218], "original": "<=", "replacement": "<",
                  "line": 14, "stmt_line": 14 },
      "duration_ms": 149, "test_ms": 0 },
    { "status": "killed",
      "mutant": { "id": "/repo/src/calculator.py@45:arith-op-swap:+->-", "…": "…" },
      "killer": "tests/test_calculator.py::test_add",
      "duration_ms": 135, "test_ms": 0 },
    { "status": "skipped",
      "mutant": { "id": "/repo/src/calculator.py@11:exp:numeric-type-swap:int->float", "…": "…" },
      "filter": "experimental" }
  ]
}
```

### `summary`

| Field | Meaning |
|---|---|
| `total` | Every generated mutant, skipped ones included. |
| `killed`, `survived`, `timed_out`, `skipped`, `equivalent`, `errored` | Count per `status`. |
| `mutation_score` | `(killed + timed_out) / scored`, percent, one decimal. **Read `scored` first:** when it is `0`, this is a placeholder `100.0`, not a perfect score. |
| `scored` | The score's denominator: `killed + timed_out + survived`. |
| `survivor_targets` | Survivors left once those another survivor at the same site subsumes are folded in: the number of tests to write. Equals `survived` when nothing folds. The score still counts every survivor. |
| `dominator_score` | Present only when a fresh [`fermut subsume`](cli/subsume.md) store covers every scored mutant. |
| `skipped_by_filter` | `skipped` split by the filter that dropped each mutant (`ty`, `coverage`, `operator`, ...). Absent when nothing was skipped. |
| `score_interval` | Present only for `--sample` runs: `{low, high}`, the 95% confidence interval of the score in percent. `scored` is the sample size. See [Reading a sampled score](../guides/filters.md#reading-a-sampled-score). |
| `inferred_killed`, `observed_score` | Present only for `--only-dominators` runs: kills inferred rather than run, and the score over observed verdicts alone. |

### Top level

| Field | Meaning |
|---|---|
| `schema_version` | Version of this report shape, currently `1`. Raised only by a breaking change; new fields don't raise it. Absent from older reports. |
| `shard` | `{"index": i, "total": n}` for one shard of a `--shard i/n` run; absent otherwise. |
| `config_hash` | Hash of the settings that change verdicts, with `--shard` ignored, so every shard of one run agrees. History compares only runs with the same hash. |
| `duration_ms` | Wall time of the run. After `merge`, the sum across shards. |
| `coverage_selection` | Whether the run loaded per-test coverage, so uncovered mutants were skipped and every survivor is on a line some test runs. After `merge`, true if any input was. Absent from older reports. |
| `projects` | After a [`merge DIR=REPORT`](cli/merge.md#projects-dirreport) only: one `{dir, config_hash, killed, survived, timed_out, skipped, errored, equivalent, inferred_killed}` per project, worst score first. |
| `env` | Where the run happened. `fermut_version`, `build` (git commit, `-dirty` for a build with local changes, `unknown` outside git), `ruff` (the pinned ruff release), `os`, `arch`, `command` (fermut's argv), `runner`, `python` (the interpreter the tests ran on) and `python_version` (absent if that interpreter couldn't be run). `packages` maps test-stack distributions and every installed pytest plugin to its version. After `merge`, the first input's. Absent from older reports. |
| `outcomes` | One entry per generated mutant. |

### Outcomes

Each outcome has a `status` and a `mutant`, plus fields that depend on the
status:

| `status` | Extra fields | Counts toward the score |
|---|---|---|
| `killed` | `killer`: node id of the failing test, when known. `killer_output`: with `--keep-output`, the last lines (at most 1,500 characters) of that test's failure; use it to tell a real kill from a test that failed for its own reasons. `inferred_from`: the dominator id, for an inferred kill. | detected |
| `timed_out` | `hung_in`: node id of the test running when time ran out, when known. | detected |
| `survived` | — | undetected |
| `skipped` | `filter`: why it never ran (below). | no |
| `equivalent` | `reason`, `source`: which detector proved it a no-op. | no |
| `error` | `message`: what went wrong. `output`: with `--keep-output`, the tail of the run's pytest output (for a kill the same tests reproduce with no mutant, the kill's failure text). | no |

`killed`, `timed_out`, `survived` and `error` may also carry `duration_ms`
(wall time of the test run) and `test_ms` (time inside tests, as fermut's
pytest plugin measured it); the difference is process, import and collection
overhead. A cached verdict keeps the timing of the run that produced it. Both
are absent when the verdict came from an older cache entry or the runner doesn't
time runs. `hung_in` needs the
[reporter plugin](cli/run.md#result-reporter-plugin) too.

Values of `filter` on a `skipped` outcome, in the order filters run:

| `filter` | Skipped because |
|---|---|
| `experimental` | An experimental operator, without `--experimental`. |
| `migrations` | A migration file (Django `migrations/0001_*.py`, Alembic `versions/*.py`), without `--mutate-migrations`. |
| `parity` | A parity-only operator, without `--parity`. |
| `profile` | The `--operators` profile (`minimal` by default) leaves it out. |
| `operator` | `--ops` / `--skip-ops` excluded the operator. |
| `shard` | Belongs to another shard. |
| `sample` | Not drawn by `--sample`. |
| `diff-only`, `since` | Outside the lines changed (`--diff-only` / `--since`). |
| `coverage` | No test executes its line. |
| `selection` | Only tests outside `--select-tests` (or deselected by pytest) cover it. |
| `ruff` | `--ruff-filter` flagged the mutated code. |
| `ty` | Introduces a new type error. |
| `tce` | Compiles to the same bytecode as the original (`--tce`). |
| `time-budget` | `--max-time` ran out before it was tested. |

### `mutant`

| Field | Meaning |
|---|---|
| `id` | `<file>@<byte offset>:<operator>:<original>-><replacement>`, with `exp:` before the operator for an experimental one and `parity:` for a parity one. Unique within a run. |
| `key` | `<file>::<def>@<offset in def>:<operator>:<original>-><replacement>`: the id that survives edits elsewhere in the file. `<def>` is the enclosing top-level `def`/`class` (`name#2` for a second definition of that name), `<offset in def>` counts bytes from its start. At module level the key is the id. Use it to name a mutant across runs (`run --mutant`, `show`, `explain`). Absent in reports from fermut v0.9.3 and older. |
| `file` | Absolute path of the source file. |
| `operator` | Operator name in kebab case, without the `exp:` / `parity:` prefix the id carries (e.g. `numeric-type-swap`). See [Operators](operators/index.md). |
| `range` | `[start, end]` byte offsets of the replaced text; `start` is the id's `@offset`. |
| `original`, `replacement` | The replaced text (the `range` span) and what replaced it. Operator swaps replace just the token (`<` → `<=`); `ror-const`, `bool-const`, `bool-operand-drop`, `not-insertion`, `region-rest`, `return-value-to-none` and `assign-value-to-none` replace the whole expression or value (`a < b` → `False`). |
| `line` | 1-based line of `range.start`. |
| `stmt_line` | First line of the enclosing statement; differs from `line` on a continuation line. |
| `body_line` | Header mutants only (decorator, parameter default, annotation): first line of the function body, whose coverage picks the tests. Omitted otherwise. |
| `site` | Present on compare and `and`/`or` mutants that the [operator profiles](operators/profiles.md) model: `start` (byte offset of the whole compare / boolean expression, shared by the site's mutants), `mask` (bitmask of the input regions where the mutant's truth differs from the original's), `minimal` (`true` when it is in the site's dominator set). |

## `fermut next`

A JSON array, best target first. Each entry is one cluster: a representative
survivor and the other survivors in the same `(file, operator)`, each within
2 lines of a neighbour (clusters chain, so one can span more than 2 lines).

| Field | Meaning |
|---|---|
| `rank` | 1 = write this test first. |
| `id`, `key`, `file`, `line`, `operator`, `original`, `replacement` | The representative survivor, as in the run report, except `key` is relative to the project root and `operator` keeps the `exp:` / `parity:` prefix (as `explain` does). |
| `cluster_size` | Survivors in the cluster, the representative included. |
| `ease` | `high`, `medium` or `low`: how directly a test can observe this operator's change. |
| `min_gain_pts` | Score points gained by killing the representative alone, counting the survivors it subsumes (they die with it). |
| `max_gain_pts` | Score points gained if one test kills the whole cluster. |
| `hint` | How to kill this operator's mutants. |
| `sibling_ids` | The cluster's other survivors. A test for the representative often kills these too. |
| `subsumed_ids` | Survivors the representative provably subsumes: killing it kills these. |
| `coverage_selected` | `false` when the run had no coverage data, so a survivor may sit on a line no test runs. |

`--max-tokens N` drops lower-ranked entries to fit `N` tokens and says how
many on stderr.

## `fermut explain --format json`

| Field | Meaning |
|---|---|
| `mutant` | `id`, `key` (relative to the project root), `file`, `line`, `operator`, `original`, `replacement`. |
| `status` | The outcome's status, except that a timed-out mutant reads `timeout` (not `timed_out`). `filter` or `error` is added for a skipped or errored mutant. |
| `source_context` | `start_line`, `mutant_line`, and `lines`: the source around the mutant (`--context N` widens it). |
| `enclosing` | `kind` (`def`, `class`, …) and `name` of the enclosing definition, when there is one. |
| `hint` | Operator-specific advice. |
| `coverage` | `covered`, and `tests`: node ids of the tests that **ran this line without noticing the change**, the first place to strengthen an assertion. `note` explains; `error` is set when the coverage file couldn't be read. Absent without coverage data. |
| `test_matches` | `symbol`, and `matches`: `{file, line}` places in the tests that mention the enclosing function. |
| `skeleton` | `name` and `code` of a pytest function to start from. |
| `llm` | With `--llm` only: `model`, `cached`, `response`, and `extracted_code` when a code block was found. |

## `fermut score`

| Field | Meaning |
|---|---|
| `score`, `killed`, `survived`, `timed_out`, `timestamp` | The latest comparable run. |
| `baseline_score`, `baseline_timestamp` | The run compared against (`--baseline N` runs back); omitted when there's none. |
| `delta` | `score - baseline_score`; omitted without a baseline. |
| `new_survivors` | Mutants that survive now and weren't survivors in the baseline run: killed then, or not tested (no test covered them, or they didn't exist yet). |
| `newly_killed` | Mutants that survived in the baseline run and are killed now. |
| `newly_excluded` | Mutants that survived in the baseline run and are now marked equivalent (ledger or equivalence check): out of the score, not killed. |
| `regressed` | `true` when the score dropped or a new survivor appeared. Also `true` when a new test covers untested code but doesn't kill every mutant there; see [`fermut score`](cli/score.md#newly-covered-code). |
| `survivor_ids_compared` | Present only as `false`, when either run predates survivor ids in history; the id lists are then empty and `regressed` reflects the score alone. |

## `fermut baseline --format json`

Documented with the command: [`fermut baseline` → Output](cli/baseline.md#output).

## History log

`.fermut/history.jsonl`: one JSON object per line, one line per recorded
run, read by `trend`, `score` and `dashboard`.

| Field | Meaning |
|---|---|
| `v` | Entry schema version. |
| `timestamp` | When the run finished (RFC 3339). |
| `mutation_score`, `killed`, `survived`, `timed_out`, `skipped`, `errored`, `equivalent`, `total` | As in the run summary, except `total` excludes `equivalent` and `mutation_score` is not rounded. |
| `duration_ms` | Wall time of the run. |
| `config_hash` | As in the run report. Runs are compared only with runs of the same hash and `fermut_version`. |
| `fermut_version`, `git_sha`, `git_branch` | Where the run came from, when known. |
| `survivor_ids` | Ids of the surviving mutants, which `score` diffs between runs. |
| `excluded_ids` | Ids of the mutants marked equivalent (a ledger entry or the equivalence check), so `score` reports a survivor that became equivalent as excluded, not killed. Absent from old entries. |
| `baseline` | `true` on the entry `fermut baseline` writes: run zero of the trend. |
| `partial` | `true` when `--max-time` ran out before every mutant was tested. Partial runs are never compared. |
| `projects` | As in the run report, on an aggregated merge's entry. Each project's `config_hash` scopes its own trend. |
