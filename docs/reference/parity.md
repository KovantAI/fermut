# Detection parity vs mutmut

The wall-clock [benchmarks](benchmarks.md) answer "is fermut fast?". This page
answers the migration-risk question a team actually cares about: **if I switch
from mutmut to fermut, do I lose detection?** It is the cross-tool comparison
[the landscape page](../concepts/landscape.md) used to defer.

Short answer, measured on four repos (re-run 2026-12-10, fermut v0.9.3):
**fermut's operators produce a mutation on ~99% of the source lines mutmut
mutates.** Of the 3,019 mutations both tools generate at the same place and
both ran, mutmut kills 5 that fermut lets survive. Three are real fermut
test-selection gaps (below); the other two survive typer's whole suite when
re-run, so mutmut's kill doesn't reproduce.

## What is (and isn't) being claimed

"Parity" is not a single number, and it is **not** a strict superset — the two
tools ship different operator catalogues, so each generates mutations the other
doesn't (fermut has `not-insertion`, `boundary-shift`, `slice-bound-drop`,
`bytes-sentinel`, …; mutmut leans harder on blanket *expression→None* and string
case-swaps). The decision-relevant measures are:

1. **Catalogue coverage (generation).** For every mutation mutmut produces, does
   fermut produce *any* mutation on that same source line? A line mutmut mutates
   but fermut never touches is a **true catalogue hole**. This deliberately
   ignores coverage filtering — it asks what fermut's operators *can* express,
   not what a given run executed.
2. **Detection-loss (execution).** Among mutations *both* tools generate
   identically (same file, source line and mutated line) and both *executed*, are
   there cases mutmut **killed** but fermut reported **survived**? Those are the
   real "switching loses you a caught bug" cases.

## Results

Four repos with a completed mutmut 3.x run, fermut generating with
`--operators classic --parity` (its full catalogue, including the opt-in
parity operators):

| Repo                  | mutmut mutations | catalogue holes | hole % | both ran | detection-loss | reproduced |
|-----------------------|-----------------:|----------------:|-------:|---------:|---------------:|-----------:|
| pyjwt 2.13.0          |            1,575 |              34 |   2.2% |      384 |              0 |          0 |
| markupsafe 3.0.3      |              247 |              12 |   4.9% |       58 |              1 |          1 |
| more-itertools 10.5.0 |            3,512 |              18 |   0.5% |    1,748 |              0 |          0 |
| typer 0.26.7          |            1,832 |              15 |   0.8% |      829 |              4 |          2 |
| **total**             |        **7,166** |          **79** | **1.1%** |  **3,019** |          **5** |      **3** |

**Both ran** is the denominator for detection: mutations both tools generate
identically (same file, same source line, same mutated line) and both executed. It is
a minority of each tool's mutants because the catalogues differ (fermut
generates 2.4–4.2× as many as mutmut, and often mutates the same line differently).

**Detection-loss** counts mutations mutmut killed and fermut let survive.
**Reproduced** counts those the whole test suite still kills when the mutant is
applied by hand (2026-12-10):

- markupsafe `Markup.splitlines(keepends: bool = False)`, default flipped
  to `True`: **a real fermut gap.** A default value is evaluated when the
  module is imported, so per-test coverage credits that line to import
  time, and fermut selects only a test that re-imports the module, not
  `test_splitting`, which calls `splitlines()` and kills the mutant when
  every test runs. Mutants in default arguments can be under-tested the
  same way elsewhere.
- typer `get_click_param`, `shell_complete=parameter_info.shell_complete` →
  `None` and `get_param_completion(parameter_info.autocompletion)` →
  `get_param_completion(None)`: **real fermut gaps.** The tests that kill
  them (`test_completion_argument`, `test_completion_option_argument`) run
  the code in a subprocess, which per-test coverage doesn't attribute to the
  test by default, so fermut never selects them. `fermut coverage
  --subprocess` catches both (typer run 2026-12-11), at 8× the run time.
- typer `possible_names[0][1].replace("-", "_")` → `"XX_XX"` (an opt-in
  `--parity` operator) and `complete_var=complete_var` → `None`: **not
  reproduced.** typer's whole suite passes with either mutant applied, so
  mutmut's kill can't be confirmed (its run can't be re-checked; see
  Caveats).

The 79 catalogue holes are edge cases, not categories:

- **32 string case-swaps** (`"Foo"`→`"FOO"`/`"foo"`) fermut skips: docstrings,
  all-caps/all-lower strings (the swap is a no-op), and backslash-escaped
  strings (case-swapping `\n`→`\N` would change the escape).
- **13 blanket *expression→None*** on bare names and deeply nested
  subexpressions that fermut's `expr-to-none` (call result / attribute /
  subscript) doesn't reach.
- **9 string-sentinel** edge cases: implicit string concatenation and
  multiline strings.
- **About 25 one-off rows**, most of them deprecation-warning strings.

### What closed the gap

This comparison drove three catalogue additions (see [operators](operators/index.md)):

- **f-string mutation** (stable) — f-strings were previously never mutated.
- **`expr-to-none`, `positional-drop`, `string-case-swap`** — opt-in `--parity`
  operators (noisy by design; they exist to broaden cross-tool overlap, not for
  normal scoring). Off by default; never counted in a default run's score.

It also surfaced and fixed a real correctness bug: a stale-`.pyc` race in the
per-worker mirror that produced **nondeterministic false survivors**. The
2026-12-10 re-run found the default-argument and subprocess-test selection
gaps above.

## Method

The comparison aligns on **source position**. `mutmut show` diffs the mutated
function alone, so its line number is an offset into the function; the
harness adds it to the function's first line in the original source (the
mutant id names the function) and checks the text there matches. fermut's
line comes from the mutant's byte range. Mutations match on file, line and
mutated line text, so a line whose text repeats in a file still pairs with
the right occurrence. All 7,166 mutmut mutants are placed this way; if one
can't be, the harness falls back to matching on line text and flags it.

- mutmut per-mutant status comes from the `exit_code_by_key` maps in
  `mutants/**/*.py.meta` (0 = survived, 1 = killed, 33 = no-test → excluded), and
  the before/after lines from `mutmut show <id>`.
- fermut's mutants come from `fermut run … --json`. The generation set includes
  coverage-`skipped` mutants (they were still *generated*); the detection set
  uses only executed (killed/survived) mutants.

## Reproduce

The harness lives in [`benchmarks/parity/`](https://github.com/KovantAI/fermut/tree/main/benchmarks/parity);
see its `README.md`. With the fixtures (`benchmarks/fixtures/fermut-<repo>`,
their venvs, and a finished mutmut run per repo) in place:

```sh
cargo build
cd benchmarks/parity
python parity_all.py                      # all four repos, ~30 min
python parity_all.py --repos markupsafe   # one repo
```

For each repo it rebuilds coverage with `fermut coverage --full`, runs
`fermut run <src> --operators classic --parity --no-cache --json …`, and
compares that report with mutmut's extracted verdicts. The per-repo summary
lands in `parity_all.json`, which is committed next to the scripts.

## Caveats

- **Four repos.** click and starlette are excluded: mutmut 3.x can't cleanly
  instrument them (click: circular import via mutmut's own CLI; starlette: the
  recorded run yielded no usable per-mutant exit codes).
- **Catalogue holes ≠ missed kills.** A hole means fermut's *operators* don't
  produce that exact mutation on that line, usually because fermut mutates the
  same line a *different* way. Detection-loss is the measure that maps to
  "switching costs you a caught bug".
- **One mutmut run per repo.** The mutmut verdicts are from a single earlier
  run whose environment is gone, so they can't be re-checked; a mutmut kill
  that was flaky would show here as a fermut loss.
- mutmut runs use its default invocation (no `type_check_command`) for an
  apples-to-apples comparison.
