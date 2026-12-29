# Case study: two private services

How fermut has worked out on two of Kovant AB's own Python services, which
are private and so not named. Kovant also makes fermut, so read this as a
vendor's own account. The figures come from CI records up to 2026-12-28.

## Setup

Both services run fermut in two places:

- **On every PR**, on the changed lines only, failing under a score of 50.
- **Weekly**, a full sweep of the main branch on 16 runners, recorded with
  [`fermut trend`](../reference/cli/trend.md).

## Score

Scores are compared only across runs with the same fermut configuration,
because changing which operators run moves the score without any test
changing.

| Service | Period | Source lines | Scored mutants | Score |
|---------|--------|--------------|----------------|-------|
| A: web backend with a database | Nov 30 – Dec 21 | 142k → 165k | 36.8k → 44.7k | 83.8 → 83.4 |
| B: integration library | Nov 23 – Dec 28 | 39k → 41k | 18.4k → 20.0k | 70.9 → 71.6 |

**The score held; it didn't climb.** A grew by 16% in three weeks and stayed
within half a point. A PR gate checks new code, so it keeps a score from
falling. Raising it takes work on old code, which neither team set out to do.

## On a single PR

The effect is easier to see on one change. In a third Kovant service, a
420-line configuration change first scored 80.0% on its own diff. After its
author added tests for the survivors it scored 98.7%, with two survivors
left that no test could tell from the original. Since August, about 40
commits in that repository mention killing surviving mutants.

## CI cost

At $0.006 per runner minute (see [In money](evaluating.md#in-money)):

| Service | Weekly full sweep, cold | PR gate run, median | PR gate run, 90th percentile |
|---------|-------------------------|---------------------|------------------------------|
| A | ~3,200 min, $19 | 6 min, $0.04 | 22 min, $0.13 |
| B | ~370 min, $2.20 | 2 min, $0.01 | 7 min, $0.04 |

## What went wrong

- **A sweep was thrown away.** On Dec 28, 11% of A's tested mutants errored
  instead of getting a verdict, over the 0.5% limit A sets, so the trend
  refused to record the score. See
  [Errored outcomes](../reference/troubleshooting/errored-outcomes.md).
- **Full sweeps outgrew their time limit.** In the same run some shards
  reached their 5.5-hour budget and left about 2,800 mutants untested. A
  growing codebase needs its shard count revisited.
- **Some operators were noise.** The teams turned off operators whose
  survivors rarely pointed at a real gap, such as dropped optional keyword
  arguments. See [Selecting operators](../reference/operators/selecting.md).

## What wasn't measured

- **Bugs caught.** Nobody recorded whether a survivor led to a real bug, so
  there is no number here.
- **Developer time** spent on survivors.
- **A comparison** with the same services without fermut.
