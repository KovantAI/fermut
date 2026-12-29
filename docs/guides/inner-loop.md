# Tightening the inner loop

Once you've done a baseline run via
**[First steps](../getting-started/first-steps.md)**, the next thing
to optimize is the dev-loop cycle time: how fast you can write a
test, see whether it kills the mutant you intended, and iterate.
Two flags do most of the work — `--diff-only` and `--watch` —
plus `fermut list` as the cheap dry-run companion.

## The dev-loop one-liner

```sh
fermut coverage && fermut run src/ --tests tests/ --diff-only main --watch
```

What each flag does:

- **`--diff-only main`** — restricts mutation to lines that differ
  from `main`, so fermut only touches code you've changed on this
  branch. Massive scope reduction; most branches mutate a handful
  of lines instead of thousands.
- **`--watch`** — re-runs on every `.py` change under the source root
  (`src/` here) and the tests dir until Ctrl+C. Each pass refreshes
  the coverage for the tests you changed, and the verdict cache
  re-runs only the mutants whose code or covering tests moved. A save
  that lands while a pass is running cancels it and starts over;
  verdicts it already reached stay cached. Pair with your editor's
  save-on-blur for continuous feedback.
- **`fermut coverage`** — builds the `.coverage` database at the
  project root that keeps per-mutant test selection on (same as
  [First steps step 2](../getting-started/first-steps.md#2-get-an-honest-baseline)).
  `fermut run` finds it on its own and refreshes it when tests or
  sources change. Passing `--coverage <path>` makes the database
  yours: fermut then warns when it goes stale instead of refreshing
  it, so leave the flag off with `--watch`.

Together: feedback in seconds on whether the test you just wrote
actually kills the mutant you intended.

> **Needs git history.** `--diff-only` resolves the merge base of
> `main` and `HEAD` (`git merge-base`), then diffs it against the
> working tree — uncommitted edits are included. On a shallow clone
> (`git clone --depth 1` or CI checkout with `fetch-depth: 1`) the
> merge base isn't reachable and fermut exits with an error. Re-clone
> with full history. See
> [diff-only empty](../reference/troubleshooting/diff-only-empty.md).

## Regenerating coverage

Coverage data is a snapshot of which tests touched which lines at
the moment you ran it. When you add a new test, that test isn't in
the snapshot yet — fermut won't know to run it for any mutant.
Regenerate after each new test or test-file change.

The inner-loop way is `fermut coverage`: it re-measures **only the
test files you changed** and appends them in, so adding one test
costs that file's runtime, not a full-suite sweep.

```sh
fermut coverage && fermut run src/ --tests tests/
```

That single pair is the test→coverage→mutate cycle. To check one
survivor after writing its test, skip the full run:
`fermut coverage && fermut run --mutant '<key>'` re-runs just that mutant
and prints `survived → killed` when the test works (see
[Re-running chosen mutants](../reference/cli/run.md#rerun-mutants)). The full manual
pytest-cov recipe, the `.coverage`-vs-`coverage.json` tradeoff, and
the context-flag gotchas live in **[Coverage](coverage.md)**.

If coverage tooling is broken in your environment, pass
`--no-coverage` (leaving out `--coverage` isn't enough: a `.coverage` at the
project root is picked up on its own). fermut then runs every test against every
mutant, slower but correct.

## `fermut list` — the dry-run companion

```sh
fermut list src/
```

Enumerates every mutant the operator catalogue would emit (after
ty / diff / coverage / op-allowlist filters), without invoking
pytest. Useful for:

- Tuning `--ops` / `--skip-ops` without paying for test runs.
- Sanity-checking `--diff-only` actually scoped to what you
  expected.
- Seeing how many mutants a full run would test, and with `--estimate`
  roughly [how much test time](../reference/cli/list.md#time-estimate) they
  need.

Add `--experimental` to see what the experimental op set would add.

## Profile pairing

The **`local`** profile is purpose-built for this loop — 25% mutant
sample (seed-pinned, reproducible), all stable ops, `--timeout 15`.
Switch with:

```sh
fermut init --profile local --force
```

The sample knocks total cost down by 4× at the cost of survivor
recall. Acceptable for inner loop; not for the PR gate.

## When the loop is too slow even with `--diff-only`

If `--diff-only --watch` still feels slow, three levers in order
of impact:

1. **Check the `ty` filter is on.** It is by default, and drops about
   30–40% of covered mutants before they cost a test run. Look for a
   leftover `--no-ty-filter` or `ty_filter = false`.
2. **Tighten `--ops`.** If you only care about boundary regressions
   today, `--ops boundary-shift,ror-equality,ror-const` cuts mutant
   count dramatically (under the default `minimal` profile those are
   the ordering-compare operators; `compare-op-swap` only covers
   `==`, `!=`, `is`, `in` and chained compares there).
3. **Drop `--sample` to 10%** for stress-iteration sessions:
   `--sample 0.1`. Less recall, faster cycle.

For the team-scale equivalent (PR gate, nightly sweep), see
**[Rolling out to a team](projects.md)** and
**[CI quickstart](ci-quickstart.md)**.

## Where next

- **[Rolling out to a team](projects.md)** — when you're ready to
  share the score with the team.
- **[Survivor triage](survivor-triage.md)** — what to do with each
  surviving mutant the inner loop surfaces.
- **[Coding agents](coding-agents.md)** — same flags, agent-driven
  cadence and reward shaping.
- **[`fermut run` reference](../reference/cli/run.md)** — every flag.
