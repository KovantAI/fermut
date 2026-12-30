# GitHub Action

fermut ships four composite actions. Use them instead of copying a
workflow. They install fermut, build per-test coverage, cache verdicts
and coverage across runs, gate on the score, and publish the report to
the job summary.

| Action | Use it for |
|---|---|
| `KovantAI/fermut` | PR gate on changed lines, with a sticky PR comment. Also warms the cache from `main`. |
| `KovantAI/fermut/sweep` | Whole-tree run, or one shard of a matrix |
| `KovantAI/fermut/merge` | Combine shard reports and gate |
| `KovantAI/fermut/trend` | Combine shard reports, record a score history, and gate on regressions |

All four are released under the repository's tags. Pin to a release
tag such as `@v0.11.0`. With no `fermut-version` input, each action
installs the fermut release that matches a `vX.Y.Z` tag, or for a commit
SHA pin the version that commit was released as, so a dependabot bump of
the pin moves fermut with it. A branch ref installs the latest fermut from
PyPI. Set `fermut-version: latest` to always install the latest release.

## Permissions

A job's `permissions` scope its `GITHUB_TOKEN`. Grant each job only what
its action needs:

| Action | Permissions | Why |
|---|---|---|
| `KovantAI/fermut` | `contents: read`, `pull-requests: write` | Posts the sticky PR comment. Without it (or on a fork PR, whose token is read-only) the comment is skipped with a warning and the report stays in the job summary |
| `KovantAI/fermut` with `warm-only: "true"` | `contents: read` | Only builds and caches coverage |
| `KovantAI/fermut/sweep` | `contents: read` | Runs mutants; never give these jobs a write scope |
| `KovantAI/fermut/merge` | `contents: read` | Uses no token itself; reads only the shard artifacts of its own run |
| `KovantAI/fermut/trend` | `contents: write` | Pushes the history to the `fermut-history` branch. It runs no tests, so the write token never meets mutated code |

Set `contents: read` at the workflow level and raise it on the `trend`
job alone. A job-level `permissions` block replaces the workflow-level
one; scopes it leaves out become `none`, so list every scope the job
needs.

`trend` only pushes on the default branch. On any other branch it reads
the history and `contents: read` is enough. If a ruleset blocks
`GITHUB_TOKEN` from pushing to `fermut-history` and you can't exempt the
branch, pass a token that may bypass it, such as a GitHub App token, as
`token`.

## PR gate

Mutates only the lines the PR changed. A PR that touches no Python
reports N/A and passes.

```yaml
name: Mutation
on: pull_request

permissions:
  contents: read
  pull-requests: write   # sticky PR comment

jobs:
  fermut:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@<sha>
        with:
          fetch-depth: 0     # optional: the action deepens a shallow clone itself
      - uses: KovantAI/fermut@v0.11.0
        with:
          fail-under: "80"
```

The default `install-command` is `uv sync --all-extras --dev`. If
`pytest-cov` is missing from the resolved environment, the action
installs it there.

### Rolling it out

Start with `blocking: "false"`. A failing gate becomes a warning, but a
broken setup still fails. Remove the input once the score is stable.
Avoid `continue-on-error`, because it also hides setup failures.

### What the PR gate checks

It gates on an absolute score (`fail-under`), or, with no threshold set
anywhere, on any survivor. It never gates on a regression: the PR action
runs `fermut run --no-history`, so `args: --fail-on-regression N` fails
every run ("needs history enabled"). Gate regressions in the
[Score trend](#score-trend) job instead.

To cap the job's wall time, pass `args: --max-time <SECS>`. Mutants that
would have run after the deadline are recorded as `skipped/time-budget` and
left out of the score, so a capped run can pass with fewer mutants tested;
see [Time-boxed runs](../reference/cli/run.md#time-boxed-runs-max-time).

### Keep PRs warm

The caches are keyed per branch. Without a run on the default branch,
each new PR starts with a cold coverage build. Add a push job:

```yaml
on:
  push:
    branches: [main]
jobs:
  warm:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@<sha>
      - uses: KovantAI/fermut@v0.11.0
        with:
          warm-only: "true"
```

A scheduled [sweep](#sharded-full-sweep) on the default branch warms the
verdicts too: a PR's first run starts from the sweep's, sharded or not, and
later pushes from the PR's own. Give both the same `cache-key-prefix`. A
verdict is reused only when both run with the same settings, such as
`--timeout`.

## Sharded full sweep

For a nightly or post-merge run over the whole tree, split the mutants
across a matrix and merge the results:

```yaml
jobs:
  warm:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@<sha>
      - uses: KovantAI/fermut@v0.11.0
        with:
          warm-only: "true"

  shard:
    needs: warm
    strategy:
      fail-fast: false
      matrix:
        shard: [1, 2, 3, 4]
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@<sha>
      - uses: KovantAI/fermut/sweep@v0.11.0
        with:
          shard: ${{ matrix.shard }}/4

  merge:
    needs: shard
    runs-on: ubuntu-latest
    steps:
      - uses: KovantAI/fermut/merge@v0.11.0
        with:
          fail-under: "70"
```

The `warm` job builds the per-test coverage DB once and caches it. Every
shard then restores it under the same key instead of re-running the
whole suite under coverage. Without it, each shard rebuilds coverage on
its own, which costs N full-suite runs. The warm job and the shards must
agree on `working-directory`, `source`, `tests`, `cache-key-prefix` and
`cache-key-hash`, and run on the same OS.

Shards never gate. Each one uploads its report as
`fermut-report-shard-<i>-of-<n>`. The merge job combines them and
applies the gate. It needs no checkout. `fermut merge` fails if a shard
is missing, so a crashed shard cannot inflate the combined score.

Shards also share one verdict cache. Each shard uploads its verdicts as
`fermut-report-verdicts-shard-<i>-of-<n>`, even when it fails or is
cancelled; the merge (or trend) job folds them into one cache with
[`fermut cache merge`](../reference/cli/cache.md) and saves it, even when
the merge itself fails. Next run, every shard restores that pooled cache,
so it holds each shard's mutants whatever the shard count. The merge job
needs the shards' `cache-key-prefix`, and must run on their OS.

A shard killed by the job's `timeout-minutes` uploads no report, and by
default the jobs that `needs:` it are skipped, its verdicts with them. Give
the merge (or trend) job `if: ${{ always() }}`: it still refuses the score
for the missing shard, but pools what every shard reached. Better still,
cap shards with `--max-time` (below) so they stop before the limit.

To sweep without sharding, leave `shard` empty. That run gates directly
and keeps its own cache, saved every run even when the gate fails.

`merge` reads no `fermut.toml` (it needs no checkout), so an empty
`fail-under` there fails on any survivor. Set it explicitly.

### Cap each shard's wall time

A shard that runs into the job's time limit is cancelled and uploads
nothing, and `merge` then fails on the missing shard. To stay under the
limit, give each shard a budget with `args: --max-time <SECS>`, and add a
leftover job that tests what the shards didn't start:

```yaml
  shard:
    # ... as above, plus:
      - uses: KovantAI/fermut/sweep@v0.11.0
        with:
          shard: ${{ matrix.shard }}/4
          args: --max-time 2400

  leftovers:
    needs: shard
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@<sha>
      - uses: KovantAI/fermut/sweep@v0.11.0
        with:
          leftovers: "true"

  trend:            # or merge
    needs: [shard, leftovers]
    # ...
        with:
          require-complete: "true"
```

The leftover job merges the shard reports, tests only the mutants a shard
skipped at its deadline, and uploads `<artifact-name>-shard-leftover`,
which `merge` and `trend` pick up with the shards. With nothing left it
stops after installing the project. `require-complete: "true"` (trend only)
refuses to record a run that still has untested mutants. Leftovers work for
a single project only: `leftovers` refuses a `project`.

## Score trend

To track the score over time, replace `merge` with `trend` in the
sharded sweep above and run it on a schedule:

```yaml
on:
  schedule:
    - cron: "0 3 * * *"

permissions:
  contents: read        # warm and shard jobs run mutated code: read-only

jobs:
  # warm and shard jobs as above
  trend:
    needs: shard
    runs-on: ubuntu-latest
    permissions:
      contents: write   # push the fermut-history branch
    steps:
      - uses: actions/checkout@<sha>
      - uses: KovantAI/fermut/trend@v0.11.0
        with:
          fail-on-regression: "1"
```

`trend` merges the shard reports, turns the merged report into one
history entry, and appends it to `.fermut/history.jsonl`. It writes
`fermut trend` to the job summary and fails when the score dropped more
than `fail-on-regression` points against the previous comparable run
(see below). It needs a checkout, because the entry's git sha and branch are
read from it.

It refuses to record a run that would corrupt the trend, and fails
instead:

- **No scored mutants.** A vacuous 100% is never recorded.
- **More than `max-errored` errored mutants**, when that input is set.
- **A restored history with malformed lines.** Appending to it would
  hide the damage.

`blocking: "false"` turns the first two refusals, and the gates, into
warnings. A malformed history always fails the job, as does a merge that
wrote no history entry.

History lives on the `fermut-history` orphan branch, one file per run
under `entries/` (`<timestamp>-<sha>.json`), so concurrent runs never
conflict and nothing evicts it. Entries are recorded without
`survivor_ids`, which would add about 1MB per run on a large suite, so
`fermut trend --diff` shows no new survivors on this history; the
merged report in the `<artifact-name>-trend` artifact lists them. Only runs on the default branch push to
it, which is why the job needs `contents: write` (see
[Permissions](#permissions)). If a ruleset covers every branch, exempt
`fermut-history` or pass a token that may bypass it as `token`;
otherwise the push is rejected. An unreachable branch fails the job
rather than starting an empty trend.

`delta` and the regression gate compare against the previous entry on
the **same branch** (entries with no recorded branch match any branch)
with the **same `config_hash` and fermut version**. Either one moves the
score without the tests changing, so a config edit or a fermut upgrade
re-baselines: that run has no comparable prior, `delta` is empty, and
the gate applies again from the next run.
A run on another named branch restores the default branch's history but
finds no earlier entry of its own, so `delta` is empty and
`fail-on-regression` never fires there. Set `history-branch: ""` to
persist `history-path` yourself instead. A run that gets past the
record step also uploads the merged report and the history as the
`<artifact-name>-trend` artifact; a refused record fails before the
upload.

| Input | Default | Purpose |
|---|---|---|
| `fail-on-regression` | — | Max score drop in points vs the previous run. Empty disables it |
| `fail-under` | — | Absolute score floor. Unlike `merge`, survivors alone never fail a trend run |
| `max-errored` | — | Refuse to record a run with more errored mutants than this: a count (`"0"`) or a share of tested mutants (`"0.5%"`) |
| `history-path` | `.fermut/history.jsonl` | History file, relative to `working-directory` |
| `history-branch` | `fermut-history` | Orphan branch holding the history. Change it to start a new trend; empty disables persistence |
| `default-branch` | repository default | The only branch whose runs push the history |
| `token` | `github.token` | Reads and pushes `history-branch`. Needs `contents: write` on the default branch |
| `config-hash` | — | Override for the entry's `config_hash`. Empty uses the one the shards agree on (their config with `--shard` ignored) |
| `limit` | `20` | Trend rows in the job summary |

`trend` also takes `working-directory`, `artifact-name`, `blocking`,
`cache-key-prefix` and `fermut-version`, and `projects` (see [Monorepo](#monorepo)). It outputs `score`, `scored`, `killed`, `survived`,
`errored` and `report-json` (no `report-markdown`), plus `delta`
(points vs the previous comparable run, empty when there is
none), `recorded`, and `history` (the history file path).

## Code scanning

The PR gate already annotates survivors and comments on the PR. To also
track them as [code scanning](https://docs.github.com/en/code-security/code-scanning)
alerts, which persist across runs and can be dismissed, write a SARIF report
and upload it:

```yaml
name: Mutation alerts
on:
  schedule:
    - cron: "0 3 * * *"

permissions:
  contents: read
  security-events: write   # upload-sarif

jobs:
  fermut:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@<sha>
      - uses: KovantAI/fermut/sweep@v0.11.0
        with:
          blocking: "false"
          args: --sarif fermut.sarif
      - uses: github/codeql-action/upload-sarif@<sha>
        if: ${{ !cancelled() && hashFiles('fermut.sarif') != '' }}
        with:
          sarif_file: fermut.sarif
          category: fermut
```

- Survived mutants are `warning` alerts, errored ones `note`.
- Upload whole-tree reports for the default branch. An alert missing from the
  latest upload counts as fixed, so a `--diff-only` or single-shard report
  would close the rest. For a sharded sweep, upload the output of
  `fermut merge --sarif`, run in a checkout.
- In a monorepo, give each project's upload its own `category`.
- `upload-sarif` warns about an "inconsistent fingerprint value" for each
  result. That is expected: fermut's fingerprint follows the mutant rather
  than the text of its line, and GitHub keeps it.
- GitHub rejects a report with more than 25,000 results and shows the top
  5,000.
- `--sarif` needs a fermut release newer than 0.11.0.

## Monorepo

To pool several projects into one score, trend and PR comment, add a
`project` axis to the sweep matrix and list the same dirs in `merge` (or
`trend`) as `projects`:

```yaml
jobs:
  sweep:
    strategy:
      fail-fast: false
      matrix:
        project: [packages/auth, packages/billing]
        shard: [1, 2]
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@<sha>
      - uses: KovantAI/fermut/sweep@v0.11.0
        with:
          project: ${{ matrix.project }}
          shard: ${{ matrix.shard }}/2
  merge:
    needs: sweep
    runs-on: ubuntu-latest
    steps:
      - uses: KovantAI/fermut/merge@v0.11.0
        with:
          fail-under: "70"
          projects: |
            packages/auth
            packages/billing
```

`project` replaces `working-directory` and names the artifact
`<artifact-name>-proj-<dir with / as -->[-shard-<i>-of-<n>]`. A project
run never gates, sharded or not. `projects` downloads those artifacts and
runs [`fermut merge DIR=REPORT`](../reference/cli/merge.md#projects-dirreport).
It fails when a listed project has no report, or a report belongs to no
listed project. The gate and outputs use the pooled score; the Markdown
report adds a per-project table. With `trend`, the regression gate also
checks every project on its own `config_hash`.

Each project caches its own coverage DB and verdicts, and the next run
restores them, so only the first run builds coverage from scratch. A
project sweep can't use a `warm` job: `warm-only` is a PR-gate input, and
its cache key isn't per project. Leftover waves don't support projects
either (see [Cap each shard's wall time](#cap-each-shards-wall-time)).

### Monorepo PR gate

The PR action has no `project` input. Run one job per package with
`working-directory`, and give each its own `cache-key-prefix`: the PR
gate's cache keys aren't per directory, so packages would otherwise
restore each other's coverage. Every report starts with the same sticky
marker, so with `comment: "true"` the packages overwrite one PR comment.
Turn the action's comment off and post each package's report under its own
marker:

```yaml
jobs:
  fermut:
    strategy:
      fail-fast: false
      matrix:
        package: [packages/auth, packages/billing]
    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: write
    steps:
      - uses: actions/checkout@<sha>
      - id: fermut
        uses: KovantAI/fermut@v0.11.0
        with:
          working-directory: ${{ matrix.package }}
          cache-key-prefix: fermut-${{ strategy.job-index }}
          artifact-name: fermut-report-${{ strategy.job-index }}
          comment: "false"
          fail-under: "80"
      - if: ${{ !cancelled() && steps.fermut.outputs.scored != '' && steps.fermut.outputs.scored != '0' }}
        env:
          GH_TOKEN: ${{ github.token }}
          PR_NUMBER: ${{ github.event.pull_request.number }}
        run: >
          uvx fermut@0.11.0 pr-comment
          --markdown "${{ steps.fermut.outputs.report-markdown }}"
          --marker "<!-- fermut:${{ matrix.package }} -->"
```

A package the PR didn't touch reports N/A, passes, and posts nothing. Each
job gates on its own score; there is no pooled PR score. To keep each
package warm, run the `warm-only` push job per package with the same
`working-directory` and `cache-key-prefix`.

## Inputs

Inputs shared by `KovantAI/fermut` and `sweep` (`merge` takes only
`fail-under`, `blocking`, `artifact-name`, `projects`, `cache-key-prefix`
and `fermut-version`):

| Input | Default | Purpose |
|---|---|---|
| `working-directory` | `.` | Project root, for monorepos |
| `source` / `tests` | from `fermut.toml` | Source root and test directory |
| `fermut-version` | match the action tag or SHA, else latest | A version, `latest`, or `project` to use the fermut already in your environment |
| `python-version` | runner default | Passed to `setup-uv` |
| `install-command` | `uv sync --all-extras --dev` | Empty skips it (install in your own step) |
| `post-install-command` | — | E.g. create a test DB against your `services:` |
| `fail-under` | from `fermut.toml` | Score threshold. When it is unset everywhere, any survivor fails |
| `blocking` | `true` | `false` turns a failing gate into a warning |
| `cache` | `true` | Cache verdicts, smart-ordering kill history and the coverage DB |
| `cache-key-hash` / `cache-key-prefix` | auto / `fermut` | Cache key control |
| `artifact-name` | `fermut-report` | Report artifact name |
| `verify-baseline` | `false` | `true` runs the whole suite once, unmutated, first and fails the job on a red suite or one slower than `--baseline-timeout` (300 s by default). Off, fermut still runs the suite for up to about 8 s to size each mutant's timeout as min(30 s, 3 × its time + 5 s), and never fails the job on it: a short suite with hanging mutants gets the faster timeouts either way. Off, a red suite counts as kills and can pass the gate, so set `true` unless another required check runs the tests. |
| `args` | — | Extra `fermut run` flags, e.g. `--ops arith-op-swap,compare-op-swap` |

PR gate only: `base-ref` (default `origin/<PR base>`), `comment`
(default `true`), `github-token`, `warm-only`. Sweep only: `shard`, `project`.

Outputs on the first three: `score` (empty when N/A), `scored`, `killed`,
`survived`, `errored`, `report-json` and `report-markdown`. The PR gate
also outputs `skipped` (`true` when the PR changed no Python).

## Private dependencies

A composite action cannot read `secrets`. Any `env:` you set on the
`uses:` step reaches every step inside the action, including the steps
that execute mutated code. Install private dependencies in your own step,
with the credentials scoped to that step, and set `install-command: ""`:

```yaml
- name: Install
  env:
    UV_INDEX_PRIVATE_PASSWORD: ${{ secrets.REGISTRY_TOKEN }}
  run: uv sync --dev
- uses: KovantAI/fermut@v0.11.0
  with:
    install-command: ""
```

## Notes

- **Runners:** Linux and macOS. On Windows runners, call the CLI
  directly; see [Windows support](../reference/policies/windows.md#running-on-a-windows-ci-runner).
- **Fork PRs:** the token is read-only, so the comment step logs a
  warning and the report stays in the job summary.
- **Services:** the action runs inside your job, so `services:` and
  `container:` work as usual.
