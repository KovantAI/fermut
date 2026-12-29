# Errored outcomes

**Symptom.** Many mutants come back as `error` (counted as `errored` in the
summary) instead of `killed` or `survived`.

An error is not a verdict: fermut couldn't tell whether the tests caught the
mutant, so it leaves it out of the score instead of guessing. Each errored
outcome carries a `message` (`fermut show <id>`, or `message` in
`last.json`). Start from it.

## `killed, but the same tests fail with no mutant applied`

**Cause.** An order-dependent or flaky test. Before counting a kill, fermut
re-runs the tests that failed, in the same order, with no mutant applied. If
they fail there too, twice in a row, the failure isn't the mutant's doing and
the kill becomes an error. The run also warns once per test list:

```text
these tests fail with no mutant applied, run in this order: tests/test_a.py::test_x tests/test_b.py::test_y; the mutants they kill are reported as errors. …
```

The usual reason is a test that depends on setup an earlier test did. The
baseline only proved the whole suite passes in its own order; a mutant runs
only the tests that cover it, a narrower selection.

**Fix.** Run the listed tests on their own, in that order, to find the one
that depends on another. Then move the shared setup into a fixture.

### Flaky tests { #flaky-tests }

A test that fails only once in that re-check still counts as a kill, because
fermut needs two failures in a row before turning a kill into an error. So a
flaky test can still produce an occasional false kill.

fermut remembers the tests it has seen flake, in `.fermut/flaky.json`: a test
that failed in that re-check and then passed, a `--schemata` kill that didn't
happen again, or a cached kill that didn't reproduce against its killing test
alone. From then on, a kill by one of those tests is re-run against that test
alone, mutant still applied, before it counts. If the test passes, the
mutant runs once more in full and that verdict is reported; the run warns:

```text
a kill by a test known to flake didn't happen again with the mutant applied; re-running the mutant
```

Kills by other tests cost nothing extra. A test that hasn't flaked for 90 days
is forgotten, and `fermut clean` forgets the whole list. In
CI, cache `.fermut/flaky.json` with `.fermut/kill-order.json` so runs keep
it. To keep flaky tests out of mutation runs altogether, deselect them in
config:

```toml
[tool.fermut]
pytest_args = ["-m", "not flaky"]
```

Scores that change between runs of the same commit are covered in
[Score swings](score-swings.md).

## `pytest exit N: … (not a kill)`

**Cause.** pytest stopped without running the tests: exit 3 (internal
error), 4 (usage error, such as a test id it doesn't collect) or 5 (no tests
collected). When the mutant itself broke an import, fermut already scores it
`killed`. These messages are for the other cases:

- **Exit 4 or 5 on many mutants** usually means coverage names test ids
  pytest no longer collects, such as a parametrize id built from data files
  that changed. Rebuild it with `fermut coverage`. Its incremental refresh
  drops ids pytest no longer collects.
- **Exit 3** is a crash in pytest or a plugin. Run one listed test with
  plain `pytest` to see the traceback.

## Anything else

The message is the error fermut hit while running the mutant, such as a
failed spawn or a mirror it couldn't build or restore. If you set
`--isolation hardlink`, drop it. Hardlinked mirrors share inodes with your
tree, so a test that rewrites a file in place changes your real source. The
default `auto` (reflink, else copy) gives each worker its own tree. If the
error persists, [open an issue](../../getting-started/getting-help.md) with
the message.

## See also

- **[Isolation modes](../cli/run-isolation.md#isolation-modes)**: what each
  mode does and when to pick which.
- **[Tests that write into the repo](../cli/run-isolation.md#tree-writes)**:
  files a test moves, deletes or rewrites are put back after every mutant.
