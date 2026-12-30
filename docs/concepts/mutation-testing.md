# Mutation testing

A short tour of what mutation testing measures, why it's worth the CI
minutes, and what fermut's specific vocabulary means. Already familiar
with mutmut or cosmic-ray? The model is the same; skip to
[Vocabulary](#vocabulary) for fermut's terminology choices.

## Why bother?

You already run `pytest`. You already track coverage. Why pay for
another tool that takes 10× longer to run?

Because **coverage measures execution, not verification**. A test that
calls a function and never asserts anything contributes to 100% line
coverage. A test that asserts `result is not None` when the function
returns a critical computed value is technically passing — but
swap the computation for `return 1` and the test still passes. The
test reaches the line; it does not check the line.

Mutation testing is the only mechanical way to find this gap. It
perturbs your code in small, deliberate ways and asks: *did any test
notice?* If no test noticed, the test suite has a hole at that
location. The hole is named, located, and reproducible — not a vague
"increase coverage" goal.

Concretely, nine of the ten mature, well-tested open-source Python
libraries we benchmark score 67–86% with fermut's defaults (the tenth,
trio, scores ~53% with a suite whose results vary between runs) ([benchmarks](../reference/benchmarks.md#cold-runs-pinned-oss-repos)),
and code that has never been mutation-tested usually starts lower. That gap is not a tooling failure; it's the difference
between "tests exist" and "tests would catch the regression you're
worried about." Closing it pays off most in code that *cannot* be
allowed to silently break — auth, billing, data migrations, parsing.

## What is mutation testing?

Mutation testing answers the question: **does your test suite actually
exercise the behavior of your code, or does it just touch the lines?**

Line coverage tells you which lines a test runs. It cannot tell you
whether the test would notice if that line was wrong. A test that calls
a function and asserts nothing produces 100% coverage and zero behavioral
guarantees.

Mutation testing fixes this by perturbing your code in small, semantically
meaningful ways — change `<` to `<=`, swap `True` for `False`, replace a
return value with `None` — and re-running the test suite against each
perturbation. The perturbation is the *mutant*.

- If the test suite **fails** on the mutant, the test detected the bug
  fermut introduced. The mutant is **killed**.
- If the test suite **passes** despite the change, there's a gap in your
  coverage. The mutant **survived**, and the surviving mutant is a
  pointer to a behavior your tests don't cover.

![One mutation: the boundary-shift operator turns return age >= 18 into return age > 18. With only a test at age 25 every test passes and the mutant survived; a test at age 18 fails on it, so it is killed.](../assets/mutation-basics.svg)

The worked example below runs exactly this.

## A complete worked example

The smallest illustration. Source, `src/age.py`:

```python
def is_adult(age: int) -> bool:
    return age >= 18
```

Test:

```python
# tests/test_age.py
from age import is_adult

def test_adult():
    assert is_adult(25) is True
```

Run fermut:

```sh
fermut run src/ --tests tests/ --json report.json
```

Output (`fermut run` and the `fermut show` listing print paths relative to the current directory):

```
SURVIVED  src/age.py:2@47 [boundary-shift] `>=` → `>`
SURVIVED  src/age.py:2@43 [ror-const] `age >= 18` → `True`
SURVIVED  src/age.py:2@50 [number-shift] `18` → `19`
SURVIVED  src/age.py:2@50 [number-shift] `18` → `17`
SURVIVED  src/age.py:2@50 [number-to-zero] `18` → `0`
SURVIVED  src/age.py:2@50 [number-to-neg] `18` → `-18`

8 mutants — killed: 1, survived: 6, timeout: 0, skipped: 1 (ty 1), equivalent: 0, errored: 0  | score: 14.3%
noisy operators (survivors ≥ kills): number-shift, boundary-shift, number-to-neg, number-to-zero, ror-const — add to `skip_ops` if their survivors aren't observably wrong
```

Eight mutants were generated from one line; one was filtered before
any test ran (the ty filter proved it type-invalid). Of the seven that
ran, only `ror-equality` (`>=` → `==`) was killed.

The `noisy operators` hint is a whole-run heuristic; with one test it
flags almost everything. Here the survivors are real gaps, so don't skip
them — write the missing tests instead.

Inspect the boundary survivor (`2` is its index in the report). The detail
view prints absolute paths; they're shortened here:

```sh
fermut show report.json 2
```

```
src/age.py:2
operator : boundary-shift
status   : survived
id       : /home/me/proj/src/age.py@47:boundary-shift:>=->>
mutation : `>=` → `>`

--- src/age.py (original)
+++ src/age.py (mutant)
@@ -1,2 +1,2 @@
 def is_adult(age: int) -> bool:
-    return age >= 18
+    return age > 18
```

What the survivors mean: the test only checks `age=25`, where every
mutant still returns `True`. It never exercises the boundary — neither
`18` (where `>=` and `>` disagree, and where `18 → 19` flips) nor `17`
(where `18 → 17`, `18 → 0`, `18 → -18` and the constant `True` all
wrongly return `True`).
That's the gap.

Write the killing test:

```python
def test_boundary():
    assert is_adult(18) is True
    assert is_adult(17) is False
```

Re-run:

```
8 mutants — killed: 7, survived: 0, timeout: 0, skipped: 1 (ty 1), equivalent: 0, errored: 0  | score: 100.0%
```

The new test pins behaviour on both sides of the boundary. Each
surviving mutant moves or removes the boundary, so at least one of the two assertions fails on the mutated
code and the mutant is killed. Mutation testing **named** the gap
(boundary not exercised); two assertions closed it.

This is the inner loop. See
**[Survivor triage](../guides/survivor-triage.md)** for reading the
output systematically, and **[Equivalent mutants](../guides/equivalent-mutants.md)**
for the cases where a survivor is unkillable by design.

## The mutation score

The canonical formula:

```
score = detected / (detected + survived)

where detected = killed + timed_out
```

In words: of the mutants that ran to a verdict, what fraction did
your tests catch? Timeouts count as detected — a mutant that wedges
the test runner *did* change observable behavior, the runner just
gave up before getting a clean fail.

Three outcomes are excluded from both sides of the ratio:

- **Skipped** — a filter (ty, ruff, coverage, diff-only, sample, op
  allowlist) dropped the mutant before pytest ran. (Inline-ignored
  mutants and docstrings are never generated, so they aren't counted
  anywhere.)
  Not evidence for or against test quality.
- **Errored** — pytest crashed in a non-test-failure way (internal
  error, a test id it can't collect). Investigate the crash; don't count it. A
  mutant that breaks an import is killed, not errored.
- **Equivalent** — a survivor the equivalence detector proved
  behaviour-identical to the original (bytecode-identical). No test can
  kill it.

Worked sample. If `fermut run` reports:

```
152 mutants — killed: 140, survived: 8, timeout: 1, skipped: 3 (coverage 3), equivalent: 0, errored: 0  | score: 94.6%
```

Then `detected = 141` (140 + 1), denominator = `141 + 8 = 149`, and
score = `141 / 149 = 94.6%`. Skipped and errored are reported but
neither side counts them.

`fermut run` prints the score and exits non-zero whenever any mutant
survived, which is what makes it useful as a CI gate.

A few things to know about the number:

- **100% is rarely achievable.** Some mutants are *equivalent* — they
  produce code that behaves identically to the original even though
  the source looks different (e.g. `x + 0` → `x - 0`). Equivalent mutants
  are noise; they reduce the achievable ceiling. fermut drops only the
  bytecode-identical ones automatically; `x + 0`-style ones stay survivors.
- **The right target depends on your domain.** Auth/financial code
  benefits from ≥ 95%. A glue layer that mostly forwards calls might
  plateau at 70% because most of its lines are trivial passthroughs that
  every mutation breaks identically. Use trends, not absolutes.
- **Tracking is more useful than the absolute number.** `fermut trend`
  exists for this — see whether each PR moves the score up or down,
  rather than chasing a fixed target.

## Vocabulary

Quick-reference table. Full alphabetical lookup in
**[Glossary](glossary.md)**.

| Term         | What it means                                                                                              |
|--------------|------------------------------------------------------------------------------------------------------------|
| [Operator](glossary.md#operator-op)     | A *kind* of mutation (e.g. `arith-op-swap`, `boundary-shift`). fermut ships 30 stable + 8 experimental.    |
| [Mutant](glossary.md#mutant)       | One specific application of an operator to one specific source location.                                   |
| [Survived](glossary.md#survived)     | The source changed, but the test suite passed anyway: a likely gap, or an [equivalent mutant](glossary.md#equivalent-mutant) no test can kill. **What you want fewer of.**     |
| [Killed](glossary.md#killed)       | The mutant changed behavior, and the test suite caught it. **What you want more of.**                     |
| [Timed out](glossary.md#timed-out)    | pytest ran past the per-mutant limit, `3 × baseline + 5 s` (capped at an explicit `--timeout`) by default. Usually means the mutant introduced an infinite loop. Counted as killed for scoring purposes. |
| [Skipped](glossary.md#skipped)      | A filter (ty, ruff, coverage, diff-only, sample, ops allowlist) refused this mutant before pytest ran. Not counted toward the score. (Inline-ignored mutants are never generated.) |
| [Errored](glossary.md#errored)      | pytest crashed in a non-test-failure way (internal error, a test id it can't collect). Investigated, but not counted toward the score. |
| [Equivalent](glossary.md#equivalent-mutant)   | A mutant that produces semantically identical code. A layered detector (AST patterns + CPython bytecode by default) auto-promotes provably-equivalent survivors to the `equivalent` outcome and drops them from the score; likely-equivalent ones stay plain survivors. |
| [Filter chain](glossary.md#filter-chain) | The composable stack of pre-flight checks every mutant runs through before pytest sees it.                  |

## The filter chain

The single biggest reason fermut is fast: every mutant runs through a
chain of cheap filters before any expensive test run. Each filter either
admits the mutant (let it proceed) or rejects it (skip).

Order is cheap → expensive:

| Stage          | Cost        | What it does                                                       |
|----------------|-------------|--------------------------------------------------------------------|
| experimental   | in-memory   | Drop experimental ops unless `--experimental`                      |
| migrations     | path match  | Drop Django `migrations/0001_*.py` and Alembic `versions/*.py` unless `--mutate-migrations` |
| parity         | in-memory   | Drop parity-tier ops unless `--parity`                             |
| profile        | in-memory   | Drop profile-gated ops the active profile doesn't enable           |
| operator       | in-memory   | Apply `--ops` allowlist and `--skip-ops` denylist                  |
| shard          | in-memory   | Keep only this shard's mutants under `--shard i/n`                 |
| sample         | in-memory   | Random subset via `--sample <ratio>`                               |
| diff-only / since | git read | Drop mutants on lines unchanged since the base: the merge-base for `--diff-only`, the given commit or date for `--since` (working tree, so uncommitted edits count) |
| coverage       | file read   | Drop mutants on lines no test executes (per-test contexts required) |
| selection      | in-memory   | Under `--select-tests`, drop mutants covered only by tests outside the selection |
| ruff           | subprocess  | Drop mutants that introduce new ruff lints (optional)              |
| ty             | in-process  | Drop mutants that introduce new ty diagnostics (embedded checker; subprocess fallback) |
| tce            | subprocess  | Drop mutants whose bytecode is identical to the original (optional, `--tce`) |

The ty filter matters because about 30–40% of covered mutants (e.g.
swapping an arithmetic op into a string-context binop) are
type-invalid — see [benchmarks](../reference/benchmarks.md#ty-filter).
Catching them with an in-process type check is much cheaper than
catching them with a pytest run.

Inline-ignore markers and the docstring auto-skip work earlier: those
mutants are never generated at all.
See the [operators reference](../reference/operators/index.md) for the
catalogue and the inline-ignore syntax, and the
[filters guide](../guides/filters.md) for how to compose them.

## Where next

- **[Configuration](configuration.md)** — how fermut's config model
  works (file vs CLI vs profile).
- **[Caching](caching.md)** — what gets cached, when it invalidates,
  why it's the iteration-speed lever.
- **[Landscape](landscape.md)** — how fermut compares to mutmut and
  cosmic-ray, and the motivation for a new tool.
- **[Isolation modes](../reference/cli/run-isolation.md#isolation-modes)** — how
  workers patch source without touching the original tree.

## What fermut doesn't do (yet)

Test prioritization used to be on this list. It now ships as smart
test ordering (on by default; `--no-smart-order` to disable): covering
tests run historical-killer first, with a coverage-breadth prior when
there's no kill history yet, and pytest's `-x` stops at the first kill.

See the [project issues on GitHub](https://github.com/KovantAI/fermut/issues)
for current status + the [roadmap](../roadmap.md) for what's planned.

Equivalent-mutant detection used to be on this list. It now ships on
by default: survivors whose compiled bytecode is identical to the
original are auto-promoted to the `equivalent` outcome and dropped from
the score denominator (`--no-equiv-detect` turns it off). Pattern-matched
identities like `x + 0` → `x - 0` compile differently, so they are only
flagged as likely-equivalent and stay survivors. See
**[equivalent-mutants guide](../guides/equivalent-mutants.md)**.
