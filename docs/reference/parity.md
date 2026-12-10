# Detection parity vs mutmut

The wall-clock [benchmarks](benchmarks.md) answer "is fermut fast?". This page
answers the migration-risk question a team actually cares about: **if I switch
from mutmut to fermut, do I lose detection?** It is the cross-tool comparison
[the landscape page](../concepts/landscape.md) used to defer.

Short answer, measured on four repos (re-run 2026-12-10, fermut 0.9.2):
**fermut's operators produce a mutation on ~99% of the source lines mutmut
mutates.** Of the 3,073 mutations both tools generate identically and both
ran, mutmut kills 2 that fermut lets survive on a line we can match
unambiguously; one is a real fermut test-selection gap (below), one is
unconfirmed. Another 37 can't be matched unambiguously; in 33 of them fermut
kills the same edit on another identical line.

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
   identically (same file + before/after source line) and both *executed*, are
   there cases mutmut **killed** but fermut reported **survived**? Those are the
   real "switching loses you a caught bug" cases.

## Results

Four repos with a completed mutmut 3.x run, fermut generating with
`--operators classic --parity` (its full catalogue, including the opt-in
parity operators):

| Repo                  | mutmut mutations | catalogue holes | hole % | both ran | detection-loss (unique line) | ambiguous match |
|-----------------------|-----------------:|----------------:|-------:|---------:|-----------------------------:|----------------:|
| pyjwt 2.13.0          |            1,575 |              33 |   2.1% |      391 |                            0 |               0 |
| markupsafe 3.0.3      |              247 |              12 |   4.9% |       58 |                            1 |               0 |
| more-itertools 10.5.0 |            3,512 |              18 |   0.5% |    1,769 |                            0 |              10 |
| typer 0.26.7          |            1,832 |              15 |   0.8% |      855 |                            1 |              27 |
| **total**             |        **7,166** |          **78** | **1.1%** |  **3,073** |                        **2** |          **37** |

**Both ran** is the denominator for detection: mutations both tools generate
identically (same file, same before and after line) and both executed. It is
a minority of each tool's mutants because the catalogues differ (fermut
generates 2.4–4.2× as many as mutmut, and often mutates the same line differently).

**Detection-loss** counts mutations mutmut killed and fermut let survive:

- **Unique line**: the mutated line's text occurs once in its file, so the
  match is certain. Two cases:
    - markupsafe `Markup.splitlines(keepends: bool = False)`, default flipped
      to `True`: **a real fermut gap.** A default value is evaluated when the
      module is imported, so per-test coverage credits that line to import
      time, and fermut selects only a test that re-imports the module, not
      `test_splitting`, which calls `splitlines()` and kills the mutant when
      every test runs. Mutants in default arguments can be under-tested the
      same way elsewhere.
    - typer `possible_names[0][1].replace("-", "_")` → `"XX_XX"` (an opt-in
      `--parity` operator): **unconfirmed.** It survives the coverage-selected
      tests; a run of the whole suite timed out instead of finishing.
- **Ambiguous match**: the line's text occurs more than once in its file
  (`continue`, `index += c`, `self.rich_help_panel = rich_help_panel`), so a
  mutmut kill at one occurrence can be paired with a fermut survivor at
  another. In 33 of the 37, fermut kills the same edit at another
  occurrence. They are listed for completeness, not counted as losses.

The 78 catalogue holes are edge cases, not categories:

- **32 string case-swaps** (`"Foo"`→`"FOO"`/`"foo"`) fermut skips: docstrings,
  all-caps/all-lower strings (the swap is a no-op), and backslash-escaped
  strings (case-swapping `\n`→`\N` would change the escape).
- **13 blanket *expression→None*** on bare names and deeply nested
  subexpressions that fermut's `expr-to-none` (call result / attribute /
  subscript) doesn't reach.
- **8 string-sentinel** edge cases: implicit string concatenation and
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
2026-12-10 re-run found the default-argument selection gap above.

## Method

The comparison aligns on **source-line content**, not line numbers — mutmut 3.x
injects a trampoline that shifts every line number, so only the *text* of the
changed line is stable across both tools' working copies.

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
- **Line-content matching is a heuristic.** mutmut's trampoline renumbers
  lines, so the harness matches on line text, and a line whose text repeats in
  a file can't be matched for certain: hence the *ambiguous match* column.
- mutmut runs use its default invocation (no `type_check_command`) for an
  apples-to-apples comparison.
