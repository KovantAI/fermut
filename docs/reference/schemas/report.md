<!-- Generated from the Rust type by `cargo test --lib schema`. Do not edit by hand; regenerate with FERMUT_BLESS_SCHEMAS=1. -->

## Run report

Source: `fermut run --json`, `fermut merge --json`, `.fermut/last.json`

The JSON report of one run, or of shards and projects merged by `fermut merge`.

| Field | Type | Required | Description |
|---|---|---|---|
| `config_hash` | string or null | no | Hash of the settings that change verdicts, with `--shard` ignored, so every shard of one run agrees. History compares only runs with the same hash. |
| `coverage_selection` | boolean or null | no | Whether the run loaded per-test coverage, so uncovered mutants were skipped and every survivor is on a line some test runs. After `merge`, true if any input was. |
| `duration_ms` | integer or null | no | Wall time of the run in milliseconds. After `merge`, the sum across shards. |
| `env` | RunEnv or null | no | Where the run happened. After `merge`, the first input's. |
| `outcomes` | array of MutantOutcome | yes | One entry per generated mutant. |
| `projects` | array of ProjectSummary | no | After a `merge DIR=REPORT` only: one entry per project, worst score first. |
| `schema_version` | integer | yes | Version of this report shape, currently `1`. Raised only by a breaking change; new fields don't raise it. |
| `shard` | Shard or null | no | The slice of a `--shard i/n` run this report covers; absent otherwise. |
| `summary` | Summary | yes | Headline counts and the score, derived from `outcomes`. |
| `suppressions` | array of string | no | On a `--diff-only`/`--since` run: what the diff adds that can raise the score without a test (ignore markers, ledger entries, changed `ops`/`skip_ops`/`exclude`/`fail_under`/... settings), one line each. |

### Mutant

A single source-level mutation: replace `range` in `file` with `replacement`.

| Field | Type | Required | Description |
|---|---|---|---|
| `body_line` | integer | no | Header mutants only (decorator, parameter default, annotation): first line of the function body, whose coverage picks the tests. Absent otherwise. |
| `file` | string | yes | Absolute path of the source file. |
| `id` | string | yes | `<file>@<byte offset>:<operator>:<original>-><replacement>`, with `exp:` before the operator for an experimental one and `parity:` for a parity one. Unique within a run; the file part is absolute. |
| `key` | string | no | `<file>::<def>@<offset in def>:<operator>:<original>-><replacement>`: the id that survives edits elsewhere in the file. `<def>` is the enclosing top-level `def`/`class` (`name#2` for a second definition). Equal to `id` at module level. Absent in reports from fermut v0.9.3 and older. |
| `line` | integer | yes | 1-based line the mutated range starts on. |
| `operator` | Operator | yes | The mutation operator. |
| `original` | string | yes | The replaced text (the `range` span). |
| `range` | array of integer | yes | `[start, end]` byte offsets of the replaced text; `start` is the id's `@offset`. |
| `replacement` | string | yes | What replaced it. |
| `site` | SiteTag or null | no | Present on compare and `and`/`or` mutants that the operator profiles model; absent elsewhere. |
| `stmt_line` | integer | yes | First line of the enclosing statement; differs from `line` on a continuation line. |

### MutantOutcome

One mutant's verdict. `status` tells the variants apart; the other fields depend on it.

#### MutantOutcome: `status` = `killed`

A test failed with the mutant in place. Counts as detected.

| Field | Type | Required | Description |
|---|---|---|---|
| `duration_ms` | integer | no | Wall time of the test run in milliseconds, spawn to exit (or to the kill on a timeout). Absent when the verdict came from an older cache entry or the runner doesn't time runs. |
| `inferred_from` | string or null | no | For a kill inferred rather than run (`--only-dominators`): the id of the dominator whose killing test is in this mutant's recorded kill-set. Counted in the score. |
| `killer` | string or null | no | Node id of the failing test, when known. |
| `killer_output` | string or null | no | With `--keep-output`: the last lines (at most 1,500 characters) of the killer's failure. Tells a real kill from a test that failed for its own reasons. |
| `mutant` | Mutant | yes | The mutation. |
| `status` | `"killed"` | yes | Always `killed` for this variant. |
| `test_ms` | integer or null | no | Milliseconds inside tests, as fermut's pytest plugin measured them: call phases of passing tests plus every failed phase. `duration_ms - test_ms` is roughly process, import and collection overhead. |

#### MutantOutcome: `status` = `survived`

Every test passed with the mutant in place. Counts against the score.

| Field | Type | Required | Description |
|---|---|---|---|
| `duration_ms` | integer | no | Wall time of the test run in milliseconds, spawn to exit (or to the kill on a timeout). Absent when the verdict came from an older cache entry or the runner doesn't time runs. |
| `mutant` | Mutant | yes | The mutation. |
| `status` | `"survived"` | yes | Always `survived` for this variant. |
| `test_ms` | integer or null | no | Milliseconds inside tests, as fermut's pytest plugin measured them: call phases of passing tests plus every failed phase. `duration_ms - test_ms` is roughly process, import and collection overhead. |

#### MutantOutcome: `status` = `timed_out`

The tests ran out of time with the mutant in place. Counts as detected.

| Field | Type | Required | Description |
|---|---|---|---|
| `duration_ms` | integer | no | Wall time of the test run in milliseconds, spawn to exit (or to the kill on a timeout). Absent when the verdict came from an older cache entry or the runner doesn't time runs. |
| `hung_in` | string or null | no | Node id of the test running when time ran out. Absent when the hang came before any test (collection, import). |
| `mutant` | Mutant | yes | The mutation. |
| `status` | `"timed_out"` | yes | Always `timed_out` for this variant. |
| `test_ms` | integer or null | no | Milliseconds inside tests, as fermut's pytest plugin measured them: call phases of passing tests plus every failed phase. `duration_ms - test_ms` is roughly process, import and collection overhead. |

#### MutantOutcome: `status` = `skipped`

Never ran. Not scored.

| Field | Type | Required | Description |
|---|---|---|---|
| `filter` | string | yes | Why it never ran: `experimental`, `migrations`, `parity`, `profile`, `operator`, `shard`, `sample`, `diff-only`, `since`, `coverage`, `selection`, `ruff`, `ty`, `tce` or `time-budget`. See the JSON output reference for each. |
| `mutant` | Mutant | yes | The mutation. |
| `status` | `"skipped"` | yes | Always `skipped` for this variant. |

#### MutantOutcome: `status` = `error`

The run failed for a reason other than a test verdict. Not scored.

| Field | Type | Required | Description |
|---|---|---|---|
| `duration_ms` | integer | no | Wall time of the test run in milliseconds, spawn to exit (or to the kill on a timeout). Absent when the verdict came from an older cache entry or the runner doesn't time runs. |
| `message` | string | yes | What went wrong. |
| `mutant` | Mutant | yes | The mutation. |
| `output` | string or null | no | With `--keep-output`: the tail of the run's pytest output. For a kill the same tests reproduce with no mutant, the kill's failure text. |
| `status` | `"error"` | yes | Always `error` for this variant. |
| `test_ms` | integer or null | no | Milliseconds inside tests, as fermut's pytest plugin measured them: call phases of passing tests plus every failed phase. `duration_ms - test_ms` is roughly process, import and collection overhead. |

#### MutantOutcome: `status` = `equivalent`

A detector proved the mutation a no-op. Not scored.

| Field | Type | Required | Description |
|---|---|---|---|
| `mutant` | Mutant | yes | The mutation. |
| `reason` | string | yes | Why the detector judged it a no-op. |
| `source` | string | yes | Which detector proved it, e.g. `bytecode-identity`, `arith-zero`. |
| `status` | `"equivalent"` | yes | Always `equivalent` for this variant. |

### Operator

Operator name in kebab case, without the `exp:` / `parity:` prefix the mutant id carries. See the operators reference for what each does. One of the project's own operators (`custom_ops`) keeps its `custom:` prefix.

One of: `arith-op-swap`, `compare-op-swap`, `bool-op-swap`, `constant-replace`, `boundary-shift`, `aug-assign-swap`, `unary-op-swap`, `number-shift`, `return-value-to-none`, `break-continue-swap`, `not-insertion`, `remove-decorator`, `default-arg-to-none`, `lambda-body-to-none`, `slice-bound-drop`, `slice-step-mutate`, `assign-value-to-none`, `number-to-zero`, `number-to-neg`, `string-to-empty`, `string-sentinel`, `bytes-sentinel`, `keyword-arg-drop`, `dict-item-drop`, `arg-to-none`, `none-to-value`, `await-drop`, `async-for-to-sync`, `async-with-to-sync`, `match-guard-negate`, `ror-equality`, `ror-const`, `bool-operand-drop`, `bool-const`, `exception-class-swap`, `bare-except`, `zero-iteration-for-loop`, `one-iteration-for-loop`, `raise-from-drop`, `numeric-type-swap`, `optional-type-drop`, `container-type-swap`, `expr-to-none`, `positional-drop`, `string-case-swap`, `region-rest`, a match of `^custom:[a-z0-9-]+$`.

### ProjectSummary (Run report)

One project's slice of an aggregated (`fermut merge DIR=REPORT`) report.

| Field | Type | Required | Description |
|---|---|---|---|
| `config_hash` | string or null | yes | The project's own `config_hash`, so its trend stays comparable when another project's config changes. |
| `dir` | string | yes | Repo-relative project root, as given on the merge command line. |
| `equivalent` | integer | yes | Mutants with status `equivalent`. |
| `errored` | integer | yes | Mutants with status `error`. |
| `inferred_killed` | integer | yes | Of `killed`, how many were inferred rather than run (`--only-dominators`). |
| `killed` | integer | yes | Mutants with status `killed`. |
| `skipped` | integer | yes | Mutants with status `skipped`. |
| `survived` | integer | yes | Mutants with status `survived`. |
| `timed_out` | integer | yes | Mutants with status `timed_out`. |

### RunEnv

| Field | Type | Required | Description |
|---|---|---|---|
| `arch` | string | yes | CPU architecture, as Rust names it (`x86_64`, `aarch64`). |
| `build` | string | yes | Git commit fermut was built from (`-dirty`, or `unknown` outside git). |
| `command` | array of string | yes | fermut's own command line, redacted: home directory as `~`, `--pytest-arg` values and `KEY=VALUE` arguments masked as `***`. |
| `fermut_version` | string | yes | fermut release that ran. |
| `os` | string | yes | Operating system, as Rust names it (`linux`, `macos`, `windows`). |
| `packages` | object of string | no | Test-stack distributions and every installed pytest plugin, by distribution name. |
| `python` | string | yes | Interpreter the tests ran on, as fermut spelled it (home as `~`). |
| `python_version` | string or null | no | Version of that interpreter; absent when it couldn't be run. |
| `ruff` | string | yes | ruff release the parser and embedded ty are pinned to. |
| `runner` | string | yes | Test runner: `pytest`, `unittest` or `rstest`. |

### ScoreInterval

95% confidence interval (Wilson) for a score measured on a sample of the mutants.

| Field | Type | Required | Description |
|---|---|---|---|
| `high` | number | yes | Upper bound, in percent, one decimal. |
| `low` | number | yes | Lower bound, in percent, one decimal. |

### Shard

Which slice of a `--shard i/n` run a report covers. Recorded so `fermut merge` can tell a missing or mismatched shard apart from a complete set.

| Field | Type | Required | Description |
|---|---|---|---|
| `index` | integer | yes | This shard's number, `i` of `--shard i/n`. |
| `total` | integer | yes | Number of shards, `n` of `--shard i/n`. |

### SiteTag

Where a mutant sits in the region model of its compare or `and`/`or` site.

| Field | Type | Required | Description |
|---|---|---|---|
| `mask` | integer | yes | Bitmask of the input regions where this mutant's truth differs from the original's. |
| `minimal` | boolean | yes | `true` when it is in the site's dominator set: no sibling mutant subsumes it. |
| `start` | integer | yes | Byte offset of the whole compare or boolean expression, shared by the site's mutants. |

### Summary

Headline numbers of the run, derived from `outcomes`. Read `scored` before `mutation_score`: when it is `0`, the score is a placeholder `100.0`.

| Field | Type | Required | Description |
|---|---|---|---|
| `dominator_score` | number or null | no | Dominator mutation score in percent. Present only when a fresh `fermut subsume` store covers every scored mutant. |
| `equivalent` | integer | yes | Mutants with status `equivalent`. |
| `errored` | integer | yes | Mutants with status `error`. |
| `inferred_killed` | integer | no | Of `killed`, how many were inferred from a dominator rather than run (`--only-dominators`). Absent when zero. |
| `killed` | integer | yes | Mutants with status `killed`. |
| `mutation_score` | number | yes | `(killed + timed_out) / scored` in percent, one decimal. A placeholder `100.0` when `scored` is `0`. |
| `observed_score` | number or null | no | The score over observed verdicts only: inferred kills removed from both numerator and denominator. Present only when `inferred_killed > 0`, so an inferred score is never read without its observed counterpart. |
| `score_interval` | ScoreInterval or null | no | 95% confidence interval for the score had every mutant been tested. Present only when `--sample` left mutants out; `scored` is the sample size. Absent when `--max-time` cut the run short or the report pools projects, as the tested mutants are then not a uniform sample. |
| `scored` | integer | yes | The score's denominator: `killed + timed_out + survived`. `0` means `mutation_score` is a placeholder, not a perfect score. |
| `skipped` | integer | yes | Mutants with status `skipped`. |
| `skipped_by_filter` | object of integer | no | `skipped` split by the filter that dropped each mutant (`ty`, `coverage`, `operator`, ...). Absent when nothing was skipped. |
| `survived` | integer | yes | Mutants with status `survived`. |
| `survivor_targets` | integer | yes | Survivors left once those another survivor at the same site subsumes are folded in: the number of tests to write. Equals `survived` when nothing folds; the score still counts every survivor. |
| `timed_out` | integer | yes | Mutants with status `timed_out`. |
| `total` | integer | yes | Every generated mutant, skipped ones included. |
