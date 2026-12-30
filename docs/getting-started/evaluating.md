# Evaluating fermut for your team

The questions a team lead asks before adopting fermut, with short answers
and links to the detail. For the rollout itself, see
**[Rolling out to a team](../guides/projects.md)**.

## Who maintains it

fermut is built and maintained by [Kovant AB](https://github.com/KovantAI),
dual-licensed MIT OR Apache-2.0 (see [License](../reference/license.md)).
Kovant runs fermut in CI on its own Python services and on fermut's own
pytest plugin, whose score is the mutation badge in the
[README](https://github.com/KovantAI/fermut#readme).

fermut is a tool Kovant AB builds for its own use and maintains actively.
Support is best-effort through GitHub issues.

- **Who decides:** see [Governance](../reference/policies/governance.md).
- **Bugs and feature requests:** [GitHub issues](https://github.com/KovantAI/fermut/issues).
  See [Getting help](getting-help.md) for what to include.
- **Security:** report privately to <security@kovant.com>, never in a
  public issue. Acknowledgement target 3 business days, fix or status
  within 30 days. See [Security](../reference/policies/security.md).

## Release cadence and stability

- **Cadence.** No fixed schedule. Since `0.3.0` (2026-08-31), a release
  has shipped every two to three weeks; the
  [changelog](https://github.com/KovantAI/fermut/blob/main/CHANGELOG.md)
  lists each one.
- **Pre-1.0 contract.** A `0.MINOR` bump may break the user-facing
  contract (CLI flags, exit codes, config keys, operator names, the JSON
  report shape); a `0.MINOR.PATCH` bump never does. Every breaking change
  is in the changelog, usually after one release of deprecation warnings.
  Pin `fermut==0.MINOR.*` to upgrade on your own schedule. See
  [Versioning](../reference/policies/versioning.md).
- **1.0** is declared once the contract has held for two consecutive
  minor releases without unplanned breakage.
- **Security fixes** go to the latest `0.x` release only.
- **Install** from public PyPI as a prebuilt wheel (no Rust toolchain)
  for Linux, macOS and Windows x86_64; see
  [Platforms](../reference/policies/platforms.md) and, for mirrors and
  provenance checks, [Enterprise and offline installs](enterprise-install.md).

## What it costs in CI

Mutation testing runs your tests once per mutant, so cost depends on the
suite more than on lines of code. Two numbers matter: the full sweep, and
the per-PR run.

**Full sweep.** Wall-clock time in real sessions on Python application
backends (not libraries):

| Codebase | First full run | Re-run, mostly cached |
|----------|----------------|-----------------------|
| Small/medium (≤ ~10k LOC src, hundreds of tests) | 10–25 min | 30–60 s |
| Large (~60k LOC+ src, thousands of tests) | 60–90 min | 5–15 min |

For pinned open-source libraries measured on one machine, see
[Benchmarks](../reference/benchmarks.md): 15 s (markupsafe) to ~12 min
(trio), most under 4 min. Windows runs are slower: no
[schemata](../reference/cli/run-schemata.md), see
[Windows support](../reference/policies/windows.md).

### In money

Estimates for a private repository on GitHub's standard Linux runner:
2 vCPUs at **$0.006 per minute**
([GitHub's price list](https://docs.github.com/en/billing/reference/actions-runner-pricing),
read 2026-12-29). Standard runners are free for public repositories, and
paid plans include some usage each month.

| Source lines | Runners | Cold sweep: low | Typical | High | Warm sweep, little changed |
|--------------|---------|-----------------|---------|------|----------------------------|
| 5k           | 1       | $0.10           | $0.50   | $1.40 | $0.04                     |
| 20k          | 4       | $0.40           | $1.90   | $5.50 | $0.15                     |
| 60k          | 8       | $1.00           | $5.70   | $16   | $0.30                     |
| 200k         | 32      | $3.60           | $19     | $55   | $1.20                     |

**A PR gate run costs 1–4 cents at the median, 4–20 cents at the 90th
percentile.** That is 2–6 and 7–32 billed minutes, from the last 25 finished
PR runs of three private services with 40k–180k source lines, setup
included and including runs that had little to mutate. It follows the size
of the diff and the speed of the tests, not the size of the repository.
Every push to a PR is a run.

The formula behind the sweep columns, to use with your own numbers:

```text
billed minutes = kLoC × minutes per kLoC + runners × setup minutes
cost           = billed minutes × price per minute
```

| Suite                                       | Minutes per kLoC | Measured on |
|---------------------------------------------|------------------|-------------|
| **Low:** library with fast unit tests       | 2                | pyjwt: 2.0  |
| **Typical:** application, tests in process or on a database | 15 | two private services: 7 and 19 |
| **High:** large application with slow tests | 45               | one private service: 45 |

- **Lines of code are a weak predictor.** The measured range is over 20×,
  driven by how long the tests that reach a mutant take. Use the row that
  fits your suite and expect to be off by 2× or more. To estimate from your
  own timings instead, run `fermut run --sample 0.05`, then
  [`fermut list --estimate`](../reference/cli/list.md).
- **How it was measured.** Complete cold sweeps on `ubuntu-latest` in
  December 2026, fermut v0.9.2–v0.10.0. The services' figures are the run
  times of all shards added up. pyjwt ran on the 4-vCPU runner public
  repositories get, so its minutes are doubled. Lines are all lines of
  `src/**/*.py`, blank lines and comments included.
- **Setup** is 6 minutes per runner here: checkout, install and coverage
  took 4–8.
- **Sharding cuts the wait, not the cost.** Each extra runner adds its
  setup minutes. GitHub ends a job after 6 hours, so a slow suite needs
  more shards anyway.
- **Warm sweep** is the setup alone, for a week when nearly every verdict
  comes from the cache. What you changed comes on top, up to the cold
  figure. Sharded sweeps with the GitHub Action need v0.11.0 or later to
  reuse verdicts reliably.

**Keeping it cheap:**

- **Gate PRs on the diff only** (`--diff-only origin/main`): a PR pays for
  the mutants on lines it changed, not the whole project.
- **Run the full sweep nightly or weekly**, split across runners with
  `--shard i/n` and joined with `fermut merge`. The
  [GitHub Action](../guides/github-action.md) does both.
- **Keep the cache warm.** Verdicts are cached and invalidated only when
  the code, settings or covering tests change, so a re-run pays only for
  what moved. See [Caching](../concepts/caching.md).
- **Build per-test coverage once** (`fermut coverage`) so each mutant runs
  only the tests that reach it. Without it every mutant runs the whole
  suite, roughly 8–10× slower on the benchmark repos.

## How much noise to expect

A survivor is either a missing test or an **equivalent mutant**: a change
no test can detect because the behavior didn't change. Equivalent mutants
are the noise in mutation testing.

- **fermut's own rate is not measured yet.** On Python, published rates are
  1.6% of all mutants for PyTation and 5.7% for Cosmic Ray. For Java and C,
  comparing compiled code alone finds 5.7% and 7.4%, and misses about half or
  more of the equivalent ones. As a share of *survivors* it's higher, since
  most mutants get killed: about 45% in one study of seven Java programs.
  Sources: [Papers](../reference/papers.md#equivalent-mutants).
- **fermut removes some automatically.** Mutants whose bytecode matches
  the original are marked `equivalent` and left out of the score; the
  default `minimal` operator profile and the `ty` filter (which drops
  30–40% of covered mutants as type errors before they run) keep low-value
  mutants out to begin with.
- **The rest you mark once.** `# fermut: ignore[op]` on the line keeps a
  known-equivalent mutant out of every later run. See
  [Equivalent mutants](../guides/equivalent-mutants.md) and
  [Survivor triage](../guides/survivor-triage.md).
- **Gate on new code first.** `--diff-only` shows each developer only the
  survivors on lines they just wrote, which is when they're cheapest to
  judge.

## What it looks like in practice

[Case study: two private services](case-study.md) has the scores, CI cost
and test changes after several months, and what wasn't measured.

## Reporting progress upward

- **Trend.** `fermut trend` records each run's score in
  `.fermut/history.jsonl` and fails CI when the score drops more than you
  allow. In GitHub Actions, the `KovantAI/fermut/trend` action keeps the
  history on a branch and writes the trend to the job summary. See
  [Trends](../guides/trends.md).
- **Dashboard.** `fermut dashboard` writes a single HTML file with the
  score chart and the current survivors, ready to attach to a report. See
  [`fermut dashboard`](../reference/cli/dashboard.md).
- **Badge.** [`fermut badge`](../reference/cli/badge.md) writes a
  [Shields endpoint](https://shields.io/badges/endpoint-badge) badge from
  the last report, or from the trend action's `score` output. A job like
  this, run after `trend` on the default branch, pushes it to an orphan
  `badges` branch:

    ```yaml
    badge:
      needs: trend
      if: github.ref == 'refs/heads/main' && needs.trend.outputs.score != ''
      runs-on: ubuntu-latest
      permissions:
        contents: write
      steps:
        - env:
            SCORE: ${{ needs.trend.outputs.score }}
            GH_TOKEN: ${{ github.token }}
            REPO: ${{ github.repository }}
          run: |
            set -euo pipefail
            mkdir badges && cd badges
            git init -q -b badges
            pipx run fermut badge --score "$SCORE" -o mutation.json
            git add mutation.json
            git -c user.name=github-actions -c user.email=github-actions@users.noreply.github.com \
              commit -q -m "mutation badge: $SCORE%"
            git push -q -f "https://x-access-token:${GH_TOKEN}@github.com/${REPO}.git" badges
    ```

    The trend job exposes the score with `outputs: score: ${{ steps.trend.outputs.score }}`
    (its trend step has `id: trend`). Then add to your README:

    ```markdown
    ![mutation](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/<org>/<repo>/badges/mutation.json)
    ```

    Private repositories need a token-authenticated badge host instead,
    since Shields can't read their raw files.
