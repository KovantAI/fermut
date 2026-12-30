# Equivalent mutants

Some surviving mutants are unkillable on purpose: the mutated code
produces exactly the same observable behavior as the original. No
test can fail on them because there's nothing to assert against.
These are **equivalent mutants**, and they're a known limitation of
every mutation-testing tool, not a fermut bug.

This page is the resolution path: recognize them, mark them, move
on. For the survivor decision tree as a whole, see
**[Survivor triage](survivor-triage.md)**.

## What "equivalent" actually means

A mutant is equivalent when, **for every input the function could
receive**, the mutated code returns the same value, raises the same
exceptions, and produces the same side effects as the original.

The canonical example:

```python
def add_offset(x: int) -> int:
    return x + 0
```

Mutant (`arith-op-swap`):

```python
return x - 0
```

`x + 0 == x - 0` for every `x`. No test will fail on the mutant
because no test *can* — the output is identical. fermut will mark
it `SURVIVED`. It's not a coverage gap; it's a logical identity the
mutator can't see.

## Recognising one

You're looking at an equivalent mutant when:

- The diff shows a change that **looks** like a substitution but is
  algebraically a no-op or symmetry.
- You can convince yourself, with a short paper proof or a `hypothesis`
  property, that no input produces different output.
- Your attempts to write a killing test all assert against the
  identity itself ("just check the value is unchanged"), which is
  the property the mutant preserves.

Common families:

| Pattern                                  | Why equivalent                                                          |
|------------------------------------------|-------------------------------------------------------------------------|
| `x + 0` → `x - 0`                        | Adding or subtracting zero is the identity for integers.               |
| `len(xs) > 0` → `len(xs) != 0`           | A length is never negative.                                            |
| `x and True` → `x or False`              | Both reduce to `bool(x)` for boolean inputs.                            |
| `len(xs) > 0` → `len(xs) >= 1`           | For integer lengths, `> 0` and `>= 1` are the same predicate.          |
| `if not flag: return None` → `if not flag: return` | Bare `return` and `return None` are byte-identical in Python.   |
| `range(n)` → `range(0, n)`               | Two spellings of the same iterator.                                    |

Watch the result's **type**, not only its value. `x * 1` → `x / 1` looks
like an identity, but `/` always returns a float: for `x = 3` the original
gives `3` and the mutant `3.0`. A test that checks the type, the `repr` or the
JSON output kills it, so it is a real gap.

Less obviously, **domain-restricted equivalence** also counts: if a
function is only ever called with `x >= 0` (enforced by the caller's
type system or an upstream check), then `abs(x)` and `x` are
equivalent in that context — even though they differ for negative
inputs in general.

## Marking an equivalent mutant

Use an inline ignore marker on the source line:

```python
def add_offset(x: int) -> int:
    return x + 0    # fermut: ignore[arith-op-swap]
```

Forms:

| Marker                                 | Effect                                          |
|----------------------------------------|-------------------------------------------------|
| `# fermut: ignore`                     | Skip every operator on this line               |
| `# fermut: ignore[arith-op-swap]`      | Skip one named operator                        |
| `# fermut: ignore[op-a, op-b]`         | Skip multiple                                  |

Prefer the **narrowest** form. `# fermut: ignore[arith-op-swap]`
keeps boundary-shift / ror-equality / etc. live on the same line;
the bare `# fermut: ignore` switches them all off and can hide real
gaps that show up later.

Re-run fermut. The ignored mutant is no longer generated at all, so it
doesn't appear in the report (not even as skipped). The score reflects
the unkillable mutant being removed from the denominator rather than
counting against you.

See the [inline-ignore reference](../reference/operators/inline-ignore.md)
for the full syntax.

### Without touching the source: `.fermut/ledger.toml`

To keep the source clean, or to accept a legacy codebase's survivors
the way a lint baseline does, list mutants by key in
`.fermut/ledger.toml` (get keys with `fermut show --format ids`, or add
entries with [`fermut ledger add`](../reference/cli/ledger.md)):

```toml
[[mutant]]
key = "src/billing.py::add_offset@11:arith-op-swap:+->-"
kind = "equivalent"          # or "accepted": a real gap you chose not to test
reason = "adding zero"
author = "ann"               # optional
```

A `survived` or `error` mutant with an entry is reported
as `equivalent` with source `ledger:equivalent` or `ledger:accepted`
and the reason, so it leaves the score's denominator (`fermut show
--status equivalent` lists them). Commands that read the report see a
ledger edit at once; the history entry (`fermut score`, `trend`, gates)
updates on the next run. The cache keeps the real verdict, so deleting an
entry counts the mutant again without re-running it. `fermut run` warns
about stale entries: a key no mutant in a tested file has any more
(edited source), or a mutant that is now killed. `fermut ledger prune
--stale` removes those; `fermut ledger remove <KEY>...` removes any entry.
A malformed ledger
fails the run rather than silently changing the score.

## Worked example

Source:

```python
# src/billing.py
def with_processing_fee(cents: int) -> int:
    # processing fee is zero for legacy accounts; kept as a constant
    # so the call site stays stable when the policy changes
    return cents + 0
```

`fermut run` reports a survivor:

```
SURVIVED  src/billing.py:5@207 [arith-op-swap] `+` → `-`
```

Diff: `+` swapped to `-`. For every possible `cents`, `cents + 0`
and `cents - 0` produce identical values. No assertion can
distinguish them — the mutant is equivalent.

Step 1: confirm equivalence. Either by inspection (adding and
subtracting zero are both the identity) or with a one-line
property test:

```python
from hypothesis import given
from hypothesis.strategies import integers

@given(integers())
def test_add_zero_equals_subtract_zero(x):
    assert x + 0 == x - 0
```

If it passes for thousands of inputs, the equivalence holds.

Step 2: mark it on the source line:

```python
def with_processing_fee(cents: int) -> int:
    return cents + 0    # fermut: ignore[arith-op-swap]
```

Step 3: re-run. The mutant is no longer generated, so it drops out of
the report entirely. The score moves up — not because tests changed, but because an
unkillable mutant is no longer counted against you.

## When you're not sure

If you can't quickly prove equivalence, **don't ignore yet**. False
positives in your "equivalent" calls compound over time and hide
real gaps. Better to leave it as a known survivor for a sprint and
revisit, than to ignore a mutant that's actually killable with the
right test.

A useful heuristic: if writing a one-line `hypothesis` property —
`@given(integers()) def test_equivalent(x): assert original(x) == mutated(x)` —
would be easy, do it. If it passes for thousands of inputs, the
ignore is justified. If it fails on one, you've found the killing
test.

## Auto-detection (the equivalent-mutant detector)

fermut runs a detector pipeline on every `SURVIVED` mutant and
promotes **provably** equivalent ones to the `equivalent` outcome,
which is excluded from the score denominator. Only a provable verdict
changes the outcome; a *likely* verdict leaves the mutant as an
ordinary `SURVIVED` with no extra marking in the report.

The pipeline, cheap-first:

| Layer | Detector       | What it does                                                                                                  | Verdict it can emit            |
|-------|----------------|---------------------------------------------------------------------------------------------------------------|--------------------------------|
| 1     | AST patterns   | Pure-Rust rules over the mutant's operator + adjacent tokens. Flags `x +/- 0`, `x * 1`, `x // 1` identities. | likely / silent (never changes the outcome on its own) |
| 2     | CPython bytecode | Compiles original and mutated source with the active interpreter and compares code-object signatures. Catches `return` vs `return None`, byte-identical rewrites. | provable / silent              |

In practice, then, a survivor becomes `equivalent` only when its
bytecode is identical to the original's. The worked example above
(`cents + 0` → `cents - 0`) compiles to different bytecode, so it
stays `SURVIVED` and needs the inline marker.

An LLM can't *prove* equivalence, so the LLM judge isn't a layer here
and never changes the score. Instead, `fermut autofix --triage` and
`fermut suggest --triage` use it to triage survivors. A survivor it
judges equivalent gets no generated test and a suggested
`# fermut: ignore[...]` marker for you to review. For the others, its
explanation of the difference steers test generation. `--triage audit`
measures how often it's wrong on your code. See
[`autofix` → Triage](../reference/cli/autofix.md#triage).

Disable the whole pass with `--no-equiv-detect` or
`equiv_detect = false`. Useful when you want to see the raw,
uncorrected `SURVIVED` set.

For the detector internals — code layout, threshold tuning,
per-rule precision/recall — read `src/equiv/` directly. Each
detector lives in its own file (`patterns.rs`, `bytecode.rs`) with
rationale in the module-level doc comment.

The detector only promotes bytecode-identical mutants. Use inline
markers for the rest: identities like `x + 0` → `x - 0`, and
domain-restricted equivalence (things only equal because of an upstream
invariant the detector can't see).

## Where next

- **[Survivor triage](survivor-triage.md)** — the full kill / ignore /
  delete decision tree.
- **[Inline ignore reference](../reference/operators/inline-ignore.md)** —
  exact marker syntax and precedence.
- **[Filters](filters.md)** — coarser pruning when you have many
  equivalent mutants in one operator family.
