# Operator profiles

`--operators <profile>` (or `operators = "<profile>"` in config) picks which
mutants fermut makes for ordering comparisons (`<`, `<=`, `>`, `>=`) and for
`and` / `or` used as a condition.

| Profile   | What you get                                                          |
|-----------|-----------------------------------------------------------------------|
| `minimal` | **Default.** Only the mutants no other mutant subsumes (3 per site).   |
| `classic` | The swaps fermut used before 0.7: 3 per `<` / `>`, 2 per `<=` / `>=`, `and` ↔ `or`. |
| `full`    | Both sets. For experiments.                                            |

`minimal` makes 0.3–6% more mutants than `classic` (11 repos, see
[Evidence](#evidence)).

!!! note "Upgrading from 0.6"
    `minimal` became the default in 0.7. Scores drop where a suite skips a
    kind of input (see below); the drop is real. `fermut trend` shows the
    switch as a config change, not a regression. To keep the old operators,
    set `operators = "classic"`. The old name `default` still works and means
    `classic`, with a deprecation warning.

## Why `minimal`

Take `if a < b:`. A test can only catch a changed comparison by picking
inputs where the change gives a different answer. There are three kinds of
input: `a < b`, `a == b`, `a > b`. Each mutant differs from `<` on some of
them:

| mutant  | differs when       | in `classic` | in `minimal` |
|---------|--------------------|:------------:|:------------:|
| `<=`    | `a == b`           | yes          | yes          |
| `!=`    | `a > b`            |              | yes          |
| `False` | `a < b`            |              | yes          |
| `>`     | `a < b` or `a > b` | yes          |              |
| `>=`    | always             | yes          |              |

A mutant that differs on more inputs is easier to kill. Any test that kills
`!=` also kills `>`, and any test at all kills `>=`. So in `classic`, two of
the three mutants are killed by almost any test. A suite that never tries
`a > b` still kills all three and scores 100%. `minimal` keeps one mutant per
kind of input, so that gap shows up as a surviving `!=`.

The minimal sets, from
[Kaminski et al. (2011) for comparisons and Just et al. (2012) for `and` / `or`](../papers.md#minimal-operator-sets):

| original  | `minimal` mutants      |
|-----------|------------------------|
| `a < b`   | `<=`, `!=`, `False`    |
| `a <= b`  | `<`, `==`, `True`      |
| `a > b`   | `>=`, `!=`, `False`    |
| `a >= b`  | `>`, `==`, `True`      |
| `a and b` | `a`, `b`, `False`      |
| `a or b`  | `a`, `b`, `True`       |

For `and` / `or`, Just et al. list a fourth mutant that fermut doesn't make:
`a == b` for `and`, `a != b` for `or`. So no mutant checks that a suite tries
`a and b` with both false, or `a or b` with both true.

Expect the score to drop where a suite skips one of the kinds of input. That
drop is real: the old score counted mutants that any test kills.

## Where it applies

- **Ordering compares with one operator.** `a < b`, not `a < b < c`, and not
  `==`, `!=`, `is` or `in`. Swapping `==` for `<=` would raise on
  unorderable values such as `None`.
- **`and` / `or` with two operands whose value is only used as a condition:**
  `if` / `elif` / `while` / `assert` tests, ternary tests, `not` operands,
  comprehension `if`s, `match` guards, and operands of such a condition.
  `x = a or default` keeps `and` ↔ `or`, because replacing it with `a` changes
  the value, not just its truth.

Everything else is the same in all profiles.

## New operators

| Operator            | Example                                              |
|---------------------|------------------------------------------------------|
| `ror-equality`      | `a < b` → `a != b`; `a <= b` → `a == b`              |
| `ror-const`         | `a < b` → `False`; `a <= b` → `True`                 |
| `bool-operand-drop` | `if a and b:` → `if (a):` / `if (b):`                |
| `bool-const`        | `if a and b:` → `if False:`; `if a or b:` → `if True:` |

`minimal` also drops the `classic` swaps it replaces (`<` → `>`, `>=`; `and` →
`or` at a covered site). `--ops` / `--skip-ops` still apply on top.

## Caveats

The argument above assumes values are fully ordered and that the result is
used as a plain `True`/`False`. Python doesn't always do that:

- `<` on sets means "subset". Two sets can be neither `<`, `==` nor `>`.
- NaN makes every comparison false.
- A custom `__lt__` can return anything.
- numpy and pandas comparisons return arrays, so `False` changes the type and
  the mutant dies on a `TypeError`.

## Evidence { #evidence }

`benchmarks/subsumption/gate.py` runs every form of each site and checks that
whenever the `minimal` mutants all die, the others die too. Across 13 repos
(click, pyjwt, starlette, typer, markupsafe, more-itertools, jinja2, flask,
werkzeug, uncertainties, pyquaternion, pvlib, pint): 1322 sites, 366 with
every `minimal` mutant killed, **0 violations**. A runtime type probe shows
23 of the checked sites compare numpy arrays, pandas objects or numpy scalars,
and uncertainties adds float-heavy comparisons. Details in
`benchmarks/subsumption/RESULTS.md`.

## Folded survivors

The same reasoning shrinks the list of survivors to fix, in every profile.
If `a < b` → `a > b` and `a < b` → `a >= b` both survive, a test that kills
`>` also kills `>=`, so there is one test to write, not two. Reports nest
`>=` under `>`; [`fermut next`](../cli/next.md) puts it in `subsumed_ids`
and counts it in the gain; the JSON summary gives `survivor_targets` (the
survivor count after folding) next to `survived`. The score itself is
unchanged.

## Score history

Any profile but `classic` feeds the run's `config_hash`, so `fermut trend`
shows a profile change, including the 0.7 switch to `minimal`, as a config
change rather than a regression. `classic` runs keep the hash they had as
`default` before 0.7.
