# Timeouts

**Symptom.** Many mutants come back `timed_out`.

**Cause.** A mutant introduced an infinite loop (e.g. swapping `<`
to `<=` on a loop condition), or your test fixture is slow.

## Fix

- If timeouts cluster on **specific** mutants (loop conditions in
  particular files), accept it — counting them as killed is the
  right call.
- If timeouts cluster on **specific tests**, raise whichever limit is
  lower (see below), or skip those tests with `--pytest-arg='-k not slow'`.
- If timeouts are uniform across the run, raise the limit. Each mutant's
  limit is `factor × baseline + 5 s` (`--timeout-factor` default `3`),
  capped at `--timeout` when you set it, else at `--baseline-timeout`.
  Raise `--timeout-factor`, or `--timeout` if yours is the cap.
  `--timeout-factor 0` drops the budget: the flat `--timeout` (default 30)
  applies.
- The [timeout budget](../cli/run.md#timeout-budgets) is on by default
  (`--timeout-factor 3`): it sizes each mutant's timeout from the baseline
  run, so hung mutants stop in seconds. With
  [schemata](../cli/run-schemata.md), a timeout is also confirmed in a
  fork with no mutant active before it counts. A run that was still
  starting tests at the deadline gets more time, once, so a slow
  machine doesn't turn survivors into timeouts.
- **`error`: "too slow to decide".** The run ran out of its extended time
  too, still making progress. It is not scored. Raise `--timeout` or lower `--jobs`.
