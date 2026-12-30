# `fermut score`

Emit the agent reward signal for the latest run: mutation score, delta vs
a baseline run, and the new-survivor / newly-killed mutant-id sets.

```sh
fermut score [PATH] [flags...]
```

Reads `.fermut/history.jsonl` and compares the most recent entry against an
earlier branch-comparable one. Built for an agent's post-iteration check —
*did this iteration help?* — so JSON is the default format.

| Flag                          | Default                  | Effect                                                          |
|-------------------------------|--------------------------|-----------------------------------------------------------------|
| `PATH`                        | `.`                      | Where to start the project-root walk.                            |
| `--history-path <p>`          | `.fermut/history.jsonl`  | Custom log location.                                             |
| `--baseline <N>`              | `1`                      | Compare against the entry `N` branch-comparable runs back. `1` is the immediately prior run. |
| `--branch <NAME>`             | none                     | Restrict current/baseline selection to this git branch. Pin to `main` in CI where the cache restores main-branch history into a PR build. |
| `--fail-on-regression <PTS>`  | off                      | Exit non-zero when the score dropped more than `PTS` points vs the baseline. Agent rollback / CI gate. |
| `--format json\|human`        | `json`                   | `json` emits the reward signal for machine consumers; `human` prints a short summary. |

## Branch selection

Without `--branch`, the comparable window is anchored on the latest entry's
branch: runs on other branches between the latest run and its predecessor
are skipped, so a feature-branch run can't become the baseline for a `main`
run. Entries with no recorded branch (detached HEAD, pre-git logs) count as
comparable on either side — the same best-effort rule the
`--fail-on-regression` gate on `fermut run` uses.

## JSON shape

```json
{
  "score": 85.0,
  "scored": 10,
  "killed": 9,
  "survived": 1,
  "timed_out": 0,
  "timestamp": "2026-06-14T11:00:00Z",
  "baseline_score": 80.0,
  "baseline_timestamp": "2026-06-14T10:00:00Z",
  "delta": 5.0,
  "new_survivors": [],
  "newly_killed": ["src/a.py@10:x->y"],
  "newly_excluded": [],
  "regressed": false
}
```

- **`scored`** — mutants the latest run scored (killed + survived + timed
  out). At `0` nothing was tested, `score` is the `100.0` placeholder, and
  `score` warns on stderr: don't treat it as a result.
- **`delta`** — `score - baseline_score`. Absent from the JSON when there is
  no prior run (e.g. the first recorded run on a branch), and also when
  either run is not comparable: scoreless, or a `--max-time` partial run.
- **`new_survivors`** — mutants surviving now that weren't survivors in the
  baseline: killed then, or not tested then (see
  [Newly covered code](#newly-covered-code)). Empty when either entry predates the survivor-id field.
- **`newly_killed`** — mutants the baseline reported as survivors that are
  now killed. The agent's progress this iteration.
- **`newly_excluded`** — mutants the baseline reported as survivors that are
  now marked equivalent, by a [`fermut ledger`](ledger.md) entry or the
  equivalence check. They left the score without a test killing them, so
  they are not progress. Older baselines are compared as before: a survivor
  that vanished counts as killed.
- **`regressed`** — `true` when the score dropped more than 0.05 pts (the
  float-noise floor) or a new survivor appeared. Consider reverting this
  iteration, unless it covered new code. Always `false` without a baseline.
- **`survivor_ids_compared`** — present and `false` only when either entry
  lacks recorded survivor ids (e.g. a baseline that predates the field).
  Then `new_survivors` / `newly_killed` / `newly_excluded` are empty regardless of reality and
  `regressed` is score-delta-only. Omitted (treat as `true`) otherwise.

`baseline_score`, `baseline_timestamp`, and `delta` are absent from the
JSON entirely when there is no prior run, rather than emitted as `null`.
`delta` alone is absent when a baseline exists but either run is scoreless
or partial; `regressed` is then driven by survivor ids only, and
`--fail-on-regression` cannot trip.

### Newly covered code

Mutants on lines no test runs are skipped and stay out of the score. A test
that reaches those lines for the first time brings them in, and the ones it
doesn't kill appear in `new_survivors`. The score can drop and `regressed` can
be `true` although the test is an improvement.

The sign is a higher `scored` than in the previous run. Then keep the test and
add assertions for the new survivors instead of reverting.

`--fail-on-regression <PTS>` exits non-zero only when `regressed` is `true`
**and** the drop exceeds `PTS`, so a non-zero exit always implies
`regressed: true` — the flag and the gate never disagree. A new survivor
with no score drop sets `regressed` but won't trip a points gate (the gate
is magnitude-based).

## Why this exists

Before `score`, an agent derived the reward signal itself — subtract the
last two `history.jsonl` scores, diff the survivor-id sets, apply a
rollback rule. `score` bakes that derivation into the binary so every
scaffold gets the same definition of "did this iteration help?" See the
**[coding agents guide](../../guides/coding-agents.md)** for the inner loop
this feeds.
