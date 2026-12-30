# Upgrading

What to do when you move to a newer fermut. fermut is pre-1.0, so a
`0.MINOR` release can break things
([versioning policy](../reference/policies/versioning.md)); this page has only
the changes that need action or move your numbers. The
[changelog](https://github.com/KovantAI/fermut/blob/main/CHANGELOG.md) has
everything.

Coming from several versions back, read every section from the top down to
your current version.

## Before any upgrade

1. Pin the minor (`fermut==0.12.*`) and bump it in a PR of its own, so a score
   change has one cause.
2. Expect one slow run. Many releases change what the verdict cache is keyed
   on, and old entries then miss once.
3. Compare scores before you raise or lower `fail_under`. A new default
   operator or filter changes which mutants are counted, not how good your
   tests are.
4. Upgrade every CI job that shares a cache or merges reports together.

## To 0.12

- **Pipelines from `fermut init --ci gitlab` or `jenkins`:** remove
  `--no-verify-baseline` from the generated file. With it, a failing test suite
  could pass the gate.
- **Signed shared cache (`FERMUT_CACHE_KEY`):** upgrade all jobs together.
  v0.11.0 and older drop the entries v0.12.0 writes.
- **Trend history:** `config_hash` changed for some projects, so
  `fermut trend` and `--fail-on-regression` start a new baseline once. This
  affects you if you set `timeout`, a `baseline_timeout` other than 300,
  `unittest_pattern`, `unittest_top_level` or `unittest_cwd`, keep a `.venv`
  inside the project, or mutate a subdirectory such as `src/`.
- **Cache:** projects that set one of those timeouts, `unittest_top_level` or
  `unittest_cwd` re-run their cached mutants once. So do projects with
  gitignored files that git tracks, or with source files no test was ever
  credited for outside what they mutate.
- **`pytest_args` now apply to `fermut coverage`.** Tests you leave out with
  `--ignore` or `--deselect` no longer count as coverage, so mutants only they
  covered are skipped.
- **`fermut baseline`** gives the grade `na` when an explicit `--sample` scores
  fewer than 30 mutants.
- **LLM commands** (`suggest`, `explain --llm`, `autofix`) default to
  `claude-sonnet-5-6`. Pass `--model` to keep another.

## To 0.11

- **Sharded sweeps with the GitHub Action:** the `merge` and `trend` actions
  now pool the shards' caches. If you set `cache-key-prefix` on `sweep`, set
  the same value on them.
- **Cache:** misses once in the default `coverage` mode.
- **Scores can rise slightly:** `getLogger(__name__)` is no longer mutated by
  `arg-to-none` and `positional-drop`; those mutants always survived.

## To 0.10

- **`fermut show` lists more.** With no selector it now includes errored and
  uncovered mutants. For the old list, use
  `fermut show --status survived --status timeout`.
- **Actions pinned to a commit SHA** install the fermut release that commit
  carries, not the latest one. Set `fermut-version: latest` for the old
  behavior.
- **Reports mask values.** `--pytest-arg` values and `KEY=VALUE` arguments show
  as `***` in the report's `env` block, and your home directory as `~`. Change
  scripts that read them from there.

## To 0.9

- **`skipped` and `total` drop** in reports and trend history (v0.9.0). Mutants
  from operators you didn't ask for are no longer listed. The score is the same.
- **Slow runs are no longer `timed_out`** (v0.9.3). A mutant run that is still
  making progress at its deadline gets more time, and counts as `error`,
  unscored, if that isn't enough. Scores can drop where slow runs used to count
  as detected.
- **The default `--timeout` no longer caps `--timeout-factor`** (v0.9.3);
  `--baseline-timeout` does. Set `--timeout` yourself to keep a hard cap.
- **`--sample-seed` picks a different subset once** (v0.9.3), so sampled scores
  move.
- **Cache:** with a `.venv` inside the project, the first run on v0.9.3 is cold.

## To 0.8

- **Exit codes (breaking):** a runtime error (bad config, failing baseline, git
  or I/O failure) exits `3`, not `1`. `1` now only means the gate failed. Check
  scripts that test for `1`. The GitHub Action fails on `3` even with
  `blocking: false`.
- **Schema migrations are skipped** (Django, Alembic), so scores and
  mutant counts move. `mutate_migrations = true` brings them back.
- **MCP runs have their own history**, `.fermut/agent-history.jsonl`. Pass
  `history_path` to write to the project's.
- **Scores can drop** where false kills are gone: a test that also fails with
  no mutant applied no longer counts as a kill, and Django workers no longer
  share one Postgres or MySQL test database.
- **Cache:** the first run misses everything. Coverage built by an older
  version is rebuilt.

## To 0.7

- **`minimal` is the default operator profile.** Scores can drop, and mutant
  counts rise by 0.3–6%. Set `operators = "classic"` to keep the old operators.
- **The profile name `default` is deprecated.** It means `classic` and warns;
  write `classic`.
- **Schemata, a memory cap per mutant and timeouts sized from the baseline** are
  on by default. If a suite misbehaves, turn them off one at a time with
  `--no-schemata`, `--no-max-memory` and `--no-timeout-factor`.
- **Tests get a private, empty `HOME`.** A suite that needs the real one fails
  its baseline; use `--no-private-home`.
- **Cache:** existing entries are invalidated once.

## Before 0.7

Treat it as a new setup: delete `.fermut/cache.json`, run
`fermut coverage --full`, then set `fail_under` again from a full run. Two
changes need edits if you upgrade from 0.6.0 or older: the `trend` action needs
`permissions: contents: write`, and its `history-cache` and `cache-key-prefix`
inputs were replaced by `history-branch` and `token` (v0.6.1). Since v0.11.0
`cache-key-prefix` is back with another meaning: the shards' verdict cache.
