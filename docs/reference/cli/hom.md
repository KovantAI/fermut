# `fermut hom`

!!! warning "Experimental"
    A research subcommand. Flags and output format may change; it warns on
    every run.

Look for **strongly-subsuming second-order mutants (SSHOMs)**. An SSHOM
combines two killed first-order mutants `f1` and `f2`. It is killed only by
tests that kill both of them: `K(h) ≠ ∅` and `K(h) ⊆ K(f1) ∩ K(f2)`.

![Higher-order mutants: f1 is killed by t1, t2, t3 and f2 by t2, t3, t4. Applying both edits gives h. If only shared killers kill h it is an SSHOM; if nothing kills it the pair is decoupled; if a test outside the overlap kills it, it is non-subsuming.](../../assets/higher-order-mutants.svg)

`K(m)` is a mutant's kill-set, the tests that fail on it (see
[`subsume`](subsume.md#what-its-for)). A first-order mutant makes one edit;
a second-order mutant makes two. An SSHOM is a pair that is at least as
hard to kill as either edit alone: only tests that catch both parents catch
it. That makes it one mutant standing in for two, and a fault that touches
two places, as many real bugs do.

`hom` measures how many SSHOMs a codebase has. It is a research tool, not a
speed-up: finding them costs a recorded run plus a test run per candidate
pair. To run fewer mutants with no extra test runs, use
[`subsume`](subsume.md) instead.

```sh
fermut run src/pkg --no-cache --record-kill-sets kill-sets.jsonl
fermut hom src/pkg --kill-sets kill-sets.jsonl --coverage .coverage
```

<!-- cli-docs: inherits run -->
`hom` takes every flag `run` accepts for building the run config (`--tests`,
`--jobs`, `--timeout`, `--runner`, `--python`, `--coverage`, the operator and
filter flags, and the rest). The flags below are specific to `hom`:

| Flag                 | Effect                                                                                     |
|----------------------|--------------------------------------------------------------------------------------------|
| `[PATH]...`          | Source roots. Use the same ones as the `--record-kill-sets` run. Default: config `source_root`, else `.`. |
| `--kill-sets <PATH>` | JSONL from `fermut run --record-kill-sets` (required).                                      |
| `--out <PATH>`       | Where to write the per-pair results as JSONL. Default `hom-results.jsonl`.                  |
| `--max-pairs <N>`    | Maximum number of candidate pairs to run, highest kill overlap first. Default `2000`. The summary reports how many pairs were dropped. |
| `--cross-function`   | Also pair mutants from different functions. Off by default: these pairs are mostly noise.  |

## Requirements

- Per-test coverage. `hom` uses it to pick which tests to run for each pair,
  and refuses to start without it.
- The pytest or rstest runner. `unittest` is refused.

## What it does

1. Loads the killed mutants from the kill-sets file. Survivors are dropped.
2. Pairs mutants that are in the same file (and, by default, the same
   function), have non-overlapping ranges, and share at least one killing test
   (`K(f1) ∩ K(f2) ≠ ∅`). An SSHOM can't exist without a shared killing test,
   so dropping the other pairs loses nothing.
3. Applies both edits and runs two stages, both with `-x`: first the shared
   killing tests (`K(f1) ∩ K(f2)`), then the remaining tests that cover
   either mutant. The second stage is skipped when there are none. A stage
   kills the pair when a test fails (pytest exit 1 or 2). Any other exit
   (an internal error, ids not collected, nothing ran) skips the pair with a
   warning.
4. Classifies each pair as `sshom`, `decoupled` (`K(h) = ∅`) or
   `non-subsuming`.

Each line of `--out` is one pair: `f1_id`, `f2_id`, `file`, `line1`, `line2`,
`class`, `k_f1`, `k_f2`, `intersection`. The stdout summary gives:

- the number of candidate pairs and how many ran;
- SSHOM density, as a percentage of the pairs that ran;
- the number of mutants that appear in at least one SSHOM. This is a loose
  upper bound on how many mutants could be removed.

## Schemata

With [schemata](run-schemata.md) on (the default where it can run), each
pair is compiled into the schema as one more case of its function's switch,
with both edits in it, and each stage runs in a fork of the shared template
instead of a fresh pytest. A pair whose edits are in different functions
(`--cross-function`) gets one case in each, under one number. The kill
confirmation and the survivor audit work as in `run`. A pair the schema
can't hold (an edit outside a function body, one that would warn at compile
time) runs the normal way. `--no-schemata` runs every pair the normal way.

See also [`subsume`](subsume.md) for first-order dominator pruning, which
needs no extra test runs.
