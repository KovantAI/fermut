# `fermut cache`

Inspect and trim the result cache (`.fermut/cache.json`) without running
tests. Each answer is decided the way a run decides it, so pass the same
run flags (`--tests`, `--timeout`, `--coverage`, `--python`, ...) as the
`fermut run` whose cache it is; a different flag reads as "run shape
changed". See [Caching](../../concepts/caching.md) for what the key holds.

```sh
fermut cache stats [PATH]... [RUN FLAGS] [--format human|json]
fermut cache report [PATH]... [RUN FLAGS] [--json <PATH>] [--fail-under <SCORE>] [--max-pending <PCT>]
fermut cache why <SELECTOR> [PATH]... [RUN FLAGS] [--format human|json]
fermut cache prune [PATH]... [RUN FLAGS] [--stale-days <DAYS>] [--dry-run]
fermut cache merge -o <OUTPUT> <INPUT>...
```

| Subcommand | Effect |
|------------|--------|
| `stats`    | Cache size, entries by status, orphan count, and how the next run would serve each mutant: `hit`, `killer_hit`, `survivor_delta`, `miss` (with a count per cause) or `filtered`. Ends with the score [so far](#score-so-far). |
| `report`   | The [whole-project report](#accumulated-report) earlier runs add up to, survivors included. Needs a release newer than 0.11.0. |
| `why`      | One line per matching mutant: its lookup, the stored entry's status, and the cause. `<SELECTOR>` is a key, id, glob or substring, as in `run --mutant`. |
| `merge`    | Combine cache files, say one per CI shard, into `<OUTPUT>`. Takes no run flags. See [Merging caches](#merging-caches). |
| `prune`    | Drop orphan entries: keys no current mutant has because their file was deleted, or the file no longer yields that mutant. Entries for files this run doesn't mutate (other packages, `exclude`d) are kept. `--stale-days` also drops old [stale entries](#stale-entries) (needs a release newer than 0.11.0). `--dry-run` only lists what would go. |

Miss causes:

| Cause               | Meaning |
|---------------------|---------|
| `no_entry`          | Never run under this key, or its code moved or changed shape. |
| `source_changed`    | The code the verdict depends on was edited (file, enclosing scope, or the code its tests run, per `cache_scope`). |
| `run_shape_changed` | Runner, interpreter, timeout, pytest args, coverage on/off, ... differ. |
| `tests_changed`     | Covering tests changed and the survivor can't be re-checked against only those. |
| `most_tests_changed` | More than half the covering tests changed, so the survivor runs fully instead of re-checking them. |
| `killer_changed`    | The test that killed it changed or no longer covers it. |
| `scope_changed`     | Covering tests or the run shape changed (no finer record kept). |
| `no_hash`           | The file couldn't be hashed. |

```console
$ fermut cache why boundary-shift
pkg/__init__.py::lt@27:boundary-shift:<-><=
  survivor_delta (cached survived): re-runs 1 of 2 covering tests: tests/test_m.py::test_lt
```

## Stale entries

When code or tests change, the old verdict stays until the mutant runs again.
That is useful for a while: switching back to a branch makes it valid again.
`--stale-days 30` drops the ones that are at least 30 days old:

```sh
fermut cache prune src --stale-days 30 --dry-run   # list them first
fermut cache prune src --stale-days 30
```

Only entries the next run would ignore (a `miss`) are dropped. A verdict that
still holds is kept, however old. An entry's age counts from when it was last
written or confirmed by a re-run; entries without a date, from fermut 0.11.0 or
older, count as oldest. `--stale-days 0` drops every stale entry.

Pass the flags your runs use: with a different `--timeout`, say, every entry
reads as stale. In CI, prune on the default branch, where the cache is
published.

## Score so far

A project too big for one run can be mutated a folder at a time
(`fermut run src/billing`, later `fermut run src/auth`). The verdicts add up
in the cache, and `fermut cache stats` on the whole source root scores them
together:

```console
$ fermut cache stats src
...
so far: score 76.0% over 25 of 25 mutants (killed 19, survived 6, timed_out 0, equivalent 0); 0 pending
```

[`fermut run --gradual --max-time <SECS>`](run.md#gradual-runs-gradual) picks
the folders for you.

Only verdicts that still hold count (`hit` and `killer_hit`), with the
[mutant ledger](ledger.md) applied. The rest are `pending`: never run, or
stale since an edit. `pending` is an upper limit: type-checking rejects some of
those mutants, but only when a run reaches them. Read the score together with that count. An edit to
import-time code makes every verdict pending. `--format json` has the same
numbers under `verdicts`; its `mutation_score` is `null` when nothing is
scored.

Build the coverage database over the whole source root first (`fermut
coverage`), on every machine that runs a part. A run outside the tree the database measured rebuilds it over the
nearest directory containing both, which makes earlier verdicts pending once.

## Accumulated report

`fermut cache report` turns those verdicts into a normal report without running
a test: survivors, errors and score as `fermut run` prints them, with each
pending mutant skipped as `time-budget`.

```sh
fermut cache report src --json report.json
fermut badge --report report.json
fermut merge report.json --html report.html --markdown report.md   # any other format
```

It exits 0 whatever the result, even with `fail_under` in the config, which is
meant for full runs. To gate on it, pass both:

```sh
fermut cache report src --fail-under 80 --max-pending 10
```

`--fail-under` looks only at mutants with a verdict, so on its own 95% over a
fifth of the project passes. `--max-pending 10` fails when more than 10% of the
mutants are pending.

It records no history. A [gradual run](run.md#gradual-runs-gradual) already
does: its entry is marked partial, and left out of trend comparisons, until
nothing is pending. From then on it is on the same trend line as a full run
with the same settings.

## Merging caches

`fermut cache merge -o OUT IN...` writes one cache holding every input's
entries. A key found in several inputs keeps the **newest** entry, whatever
the order of the inputs; entries written by fermut 0.11.0 or older have no
date and lose to any that do. On a tie the last input's entry stays. Each input's `cache.journal` is folded in, so
the verdicts of a run that was killed before it saved come along. With
[`FERMUT_CACHE_KEY`](../environment-variables.md) set, an entry that fails
verification is dropped and counted; the rest keep their signatures.
A missing input is skipped with a warning. `OUT` may also be an input:
`fermut cache merge -o .fermut/cache.json .fermut/cache.json` folds a
journal into its cache.

The smart-ordering history (`kill-order.json`) and flaky-test record
(`flaky.json`) beside each input are merged beside `OUT` too: kill counts
keep the larger per test, flaky tests their latest sighting. In both, a test
not seen to kill, or flake, for 90 days is dropped.

The [sharded sweep](../../guides/github-action.md#sharded-full-sweep) uses
it to pool its shards' caches into one that every shard restores next run.

```console
$ fermut cache merge -o .fermut/cache.json shard-1/cache.json shard-2/cache.json
merged 2 cache files into .fermut/cache.json: 12526 entries
```
