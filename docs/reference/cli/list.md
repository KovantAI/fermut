# `fermut list`

Enumerate mutations without running tests. Useful for tuning operator
filters before paying for full runs.

```sh
fermut list [PATH]... [filter flags...]
```

Accepts the full `FilterArgs` set from [`fermut run`](run.md), plus the
`--no-ty-filter` / `--ruff-filter` pre-filter toggles:

| Flag                 | Effect                                                                          |
|----------------------|---------------------------------------------------------------------------------|
| `--ops <list>`       | Allowlist operators (comma-separated kebab-case names).                         |
| `--skip-ops <list>`  | Denylist operators. Wins over `--ops`.                                          |
| `--experimental`     | Include the experimental operator set.                                          |
| `--operators <profile>` | Compare / `and`-`or` operator set (`minimal` default, `classic`, `full`). See [Operator profiles](../operators/profiles.md). |
| `--no-ty-filter`     | Skip the ty pre-filter — show every generated mutant, including type-invalid ones ty would drop. |
| `--ruff-filter`      | Enable the ruff lint pre-filter (requires `ruff` on PATH).                       |
| `--tce`              | Enable the TCE (bytecode-equivalence) pre-filter, as `run --tce`.                |
| `--parity`           | Include the parity operators (cross-tool comparison only). See [Parity operators](../operators/parity.md). |
| `--diff-only [base]` | Restrict to lines changed vs `base` (default `main`).                            |
| `--since <SPEC>`     | Restrict to lines touched since a commit or date.                                |
| `--no-diff-only`     | Override `diff_only`/`since` from config — full sweep.                          |
| `--coverage [path]`  | Filter mutants down to lines covered by per-test contexts. Same default as `run`: `.coverage` is auto-discovered when the flag is absent; a bare `--coverage` means `coverage.json`. |
| `--no-coverage`      | Override `coverage` from config — disable coverage filtering.                    |
| `--select-tests <FILE>` | Drop mutants that only tests outside `FILE` cover, as `run --select-tests` would. Needs coverage. See [Test selection](run-test-selection.md). |
| `--include <GLOB>`   | Repeatable glob (relative to source root or project root): list only matching files. Needs a fermut release newer than 0.11.0. |
| `--exclude <GLOB>`   | Repeatable glob (relative to source root or project root) pruning files before collection.       |
| `--estimate`         | Also estimate the test time. See [Time estimate](#time-estimate). Needs a fermut release newer than 0.11.0. |
| `--jobs <N>`         | With `--estimate`: worker count to estimate for. Default: `jobs` from the config, else one per CPU. |
| `--mutate-migrations` | Include Django `migrations/0001_*.py` and Alembic `versions/*.py`, as `run --mutate-migrations`. Skipped by default. |

Output is one mutant per line, as
``file:line@offset [operator] `original` → `replacement` ``, followed by a
`N mutant(s) total` summary. No pytest, no cache, no history.

**`list` applies the same pre-test filters `run` would** — the ty
type-check, coverage, and diff-scope filters all run — so by default
the list reflects exactly what `run` would test, not the raw generated
set. This matters for the experimental type-annotation operators: a
mutant like `x: int = 1.0` is generated but dropped by ty as
type-invalid, so it won't appear unless you pass `--no-ty-filter`. Use
`--no-ty-filter` to inspect the full generated catalogue; omit it to
preview the actual run scope. Pair with `wc -l` for a quick count.

## Time estimate

`--estimate` adds how much test time the listed mutants need, from the timings
earlier runs left in the cache. On a project that has never run, test a sample
first:

```sh
fermut run --sample 0.05
fermut list --estimate
```

```text
2016 mutant(s) total
about 28s of test time with 14 worker(s), if no verdict comes from the cache. The whole run takes longer: baseline, startup, equivalence checks.
94 of 2016 mutant(s) timed by earlier runs, the rest assumed average
```

A mutant counts with the time it took last, even if that verdict is out of date.
One never tested counts with the average of its file, else of the project.

Read it as a rough lower figure. The example is pyjwt, whose tests are short:
two full runs took 44s and 55s, so test time was about half. The longer the
tests, the smaller that gap should be. It also reads low when the cache holds
survivors last re-checked against only their new or changed tests.

It assumes an empty cache. To see how much of the next run the cache would
serve, use [`fermut cache stats`](cache.md).
