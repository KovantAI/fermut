# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
See [VERSIONING.md](VERSIONING.md) for the crate's stability and MSRV policy.

## [Unreleased]

### Added
- An [Upgrading](docs/guides/upgrading.md) guide: per minor release, what to
  change and which scores or caches move.
- A [Papers](docs/reference/papers.md) page with links for the research the docs
  cite, and a `CITATION.cff` for citing fermut.

### Changed
- Schemata re-runs a kill to check that it happens again only once something
  has been written into the project tree during the run, even briefly. A suite
  that never writes there no longer pays for an extra fork per kill.

### Fixed
- Installing fermut next to pytest 6 broke every pytest run in that environment
  (`module 'pytest' has no attribute 'StashKey'`), with or without `--fermut`.
- The docs gave 5.7–7.4% as the equivalent-mutant rate for Java and C. That is
  only what comparing compiled code finds; the real rate is higher.
- The Markdown report and PR comment counted timeouts as survivors in the label
  of the mutant list ("5 survivor(s)" for 1 survivor and 4 timeouts). They are
  now counted apart, and every timed-out mutant in the list says so.
- Documentation links in the README and on PyPI returned 404. They, and the
  troubleshooting link in error messages, now open the docs of the latest
  release instead of `main`.

## [0.12.0] - 2026-12-30

### Added
- Custom operators: a Python function that yields replacements for `ast` nodes,
  listed in the config as `[custom_ops]` `name = "module:function"`, adds its
  own mutants. They are named `custom:<name>` in `--ops`, `--skip-ops`,
  `[[overrides]]`, ignore markers and reports. Such a config makes every command
  that generates mutants, `fermut list` included, import that code. In the
  report's JSON Schema, `Operator` is now an `anyOf` that allows these names.
- Scores from `fermut run --sample` and `fermut baseline` come with a 95%
  confidence interval and the sample size, in the terminal, Markdown and HTML
  reports and as `score_interval` in JSON.
- `--config <file>` on every command reads that config file instead of searching
  for `fermut.toml` or `[tool.fermut]`. Paths in it are relative to its own
  directory. `fermut migrate --config` still names the file to translate.
- `fermut list --estimate` prints about how much test time the listed mutants
  need, from the timings earlier runs left in the cache. `--jobs` sets the
  worker count to estimate for.
- `include` globs (config key and `--include`) limit a run to the matching
  files; `exclude` still applies. `fermut migrate mutmut` writes mutmut's
  `only_mutate` there instead of leaving it for manual review.
- `tests` takes a list (`tests = ["tests", "integration"]`), and `--tests` on
  `fermut run` and `fermut coverage` can be repeated, for the pytest and rstest
  runners. `fermut migrate mutmut` writes the list instead of keeping only the
  first path, and merges `tests_dir` with
  `pytest_add_cli_args_test_selection`, as mutmut 3 does.
- `source_root` takes a list (`source_root = ["src", "lib"]`), and `fermut run`,
  `list`, `hom` and `cache` take several `PATH`s: one run, score and cache over
  all of them. `fermut migrate mutmut` writes the list instead of keeping only
  the first path, and reads multi-line `source_paths` in `setup.cfg`, which it
  used to join into one wrong path.
- A PR's first run of the PR gate action starts from the verdicts of the default
  branch's sharded `sweep`. Only an unsharded sweep's were used before.
- `fermut cache prune --stale-days <DAYS>` also drops old entries that changed
  code, tests or run flags have made useless. Verdicts that still hold stay.
- `fermut cache report` writes the whole-project report that runs on parts of a
  project add up to, without running tests. `--max-pending <PCT>` and
  `--fail-under <SCORE>` gate on it.
- `fermut run --gradual --max-time <SECS>` builds a whole-project result over
  several runs: untested mutants first, one folder at a time, then the oldest
  cached verdicts again with the time left.
- `fermut cache stats` ends with the score over every cached verdict that still
  holds, and how many mutants are pending, so runs on one folder at a time add
  up to a project-wide result. Under `verdicts` in `--format json`.
- `fermut run --sarif <path>` and `fermut merge --sarif <path>` write a SARIF
  2.1.0 report, so survived and errored mutants show as GitHub code scanning
  alerts and in IDE SARIF viewers. Paths and fingerprints match
  `--codequality`: a survivor inside a function stays the same alert when code
  above it moves.
- With `FERMUT_CACHE_KEY` set, the ty verdict cache (`.fermut/ty-cache.json`) is
  signed too, and ignored when it fails verification. A forged entry could skip
  a mutant without testing it. An existing unsigned file is rebuilt once.

### Changed
- `fermut suggest`, `fermut explain --llm` and `fermut autofix` use
  `claude-sonnet-5-6` by default instead of `claude-sonnet-4-6`. `--model` still
  picks another. Cached answers from the old default are not reused.
- `fermut baseline` needs at least 30 scored mutants to grade a sample. When its
  default sample has fewer, it tests every covered mutant; it did so only when
  the sample scored none. A smaller explicit `--sample` gets the grade `na`.
- fermut forgets a flaky test (`flaky.json`) that hasn't flaked for 90 days, so
  a fixed one stops costing re-checks, and a test's kill history
  (`kill-order.json`) 90 days after its last kill. Existing files keep working.
  `kill-order.json` now stores `[kills, last kill]` per test; 0.11.0 and older
  can't read that and start their history over.

### Fixed
- The Claude Code plugin's Stop hook runs when the only Python changes are in a
  new, untracked folder, or in files whose names git quotes (spaces, non-ASCII).
  It took those for no Python change and skipped the run.
- The Claude Code plugin's guard also asks before an edit that drops mutants or
  lowers the gate in a `--config` file, whatever its name. It only knew
  `fermut.toml` and `pyproject.toml`. The Stop hook can use such a file too: set
  `FERMUT_STOP_HOOK_CONFIG` to its path from the project root.
- The GitLab CI and Jenkins pipelines from `fermut init --ci` keep the baseline
  check on. They passed `--no-verify-baseline` after `fermut coverage`, which
  exits 0 when tests fail, so a failing suite could pass the gate. Remove the
  flag from pipelines already generated.
- `fermut suggest`, `fermut explain --llm` and `fermut autofix` report an error
  when the model declines or its answer is cut off at the token limit. They used
  and cached the partial answer.
- Cached LLM answers are kept per model. After a `--model` change, `fermut
  suggest`, `fermut explain --llm`, `fermut autofix` and `--triage` returned the
  previous model's answer.
- `fermut coverage` no longer tells you to run `fermut run --coverage .coverage`
  when a plain `fermut run` finds the database. The flag turned off the refresh
  of stale coverage. It also no longer says `fermut run` will use the database
  when the config's `coverage` names a different file.
- `fermut coverage` fails when `--source` (or the config's `source_root`) doesn't
  exist. It used to pass, and the next run called the database out of date. For a
  single file it measures the file's directory; it used to measure nothing.
- fermut no longer logs "no `coverage` key set" when the config sets
  `coverage = ".coverage"`.
- `fermut doctor` suggests `fermut coverage` for a missing or unusable coverage
  database, not the longer pytest command.
- Files that git tracks although a `.gitignore` matches them are now in fermut's
  copy of the project. Tests that read them (black's `tests/data`) failed only
  there, and the run stopped on a failing baseline. Edits to such files now also
  invalidate cached verdicts and coverage; projects that have some under their
  tests or source re-run their mutants and coverage once.
- fermut's copy of the project no longer gets `__pycache__` folders in test data
  directories. A suite that lists such a directory (black's `tests/data`) saw an
  extra entry, and the run stopped on a failing baseline.
- `include` and `[[overrides]]` match when the config's `source_root` starts
  with `..` (`source_root = "../src"`). They matched no file there.
- `fermut coverage`, and the refresh inside `fermut run`, apply the config's
  `pytest_args`. They ignored the key, so tests left out with `--ignore` or
  `--deselect` still ran while measuring. `--no-cov` is dropped there, and
  changing `pytest_args` rebuilds the database.
- A coverage refresh no longer re-runs an edited test file that `--ignore`
  leaves out. Its tests were recorded and then selected for mutants.
- `fermut migrate mutmut` reads `do_not_mutate`, `do_not_mutate_patterns` and
  `pytest_add_cli_args` from `setup.cfg`, where a list is one item per line.
  They went to manual review. Quotes in a migrated value are escaped.
- `fermut migrate mutmut` points CI lines that call `mutmut apply` to
  `fermut show <id> --apply`. It said there was no equivalent.
- `fermut migrate mutmut` lists `paths_to_mutate` under manual review when
  `source_paths` overrides it and a path is lost. `tests_dir` written as a list
  is read as paths; it used to end up in the config as the list's text. In
  `pytest_add_cli_args_test_selection`, `--opt=value` items such as
  `--ignore=tests/slow` move to `pytest_args`; other options and node ids go
  under manual review. An option could end up as the tests path.
- `fermut coverage` no longer prints `CoverageWarning: Couldn't use data file
  '.coverage.fermut-fingerprints.json': file is not a database` when it
  refreshes an existing `.coverage`. The refresh itself was right.
- The PR gate action, and `sweep` without `shard`, save their verdict cache on
  every run. They saved only when the gate passed and a source or config file
  had changed, so a push after a failed gate re-tested the whole diff, and a
  failing or `--max-time` sweep could repeat the same work each time.
- `fermut cache merge` keeps the newest entry of a key found in several inputs,
  not the last input's. Every shard of a sweep uploads the whole pooled cache it
  started from, so a later shard's old copy replaced the verdict an earlier
  shard had just reached, and the next sweep re-ran it. Cache entries now record
  when they were written; existing caches keep working. With `FERMUT_CACHE_KEY`
  set, 0.11.0 and older drop the entries this version writes, so upgrade every
  job that shares a signed cache together.
- A `--max-time` run whose budget is spent now still reports cached verdicts. It
  skipped every remaining mutant as `time-budget`, cached or not, so the score
  left out known results. `--only-dominators` runs no longer keep testing past
  the budget in their second pass.
- Runs on different parts of a project now share cached verdicts. If any source
  file was never credited to a test, a run on `src/billing` and one on `src`
  keyed the same mutants differently and re-ran all of them. A run on one folder
  also missed edits to such a file outside it, for example one that only a
  `conftest.py` imports, and could serve a stale verdict. Projects with such
  files outside what they mutate (`exclude`d ones, say) re-run their cached
  mutants once.
- A run outside the tree `.coverage` was measured over rebuilds it over the
  nearest directory containing both, instead of over the new path alone.
  Alternating between two folders rebuilt it, and re-ran every mutant, each time.
- `config_hash` now covers `unittest_pattern`, `unittest_top_level` and
  `unittest_cwd`. Runs that discovered different tests could share a hash, so
  `fermut trend` compared their scores. Projects that set one of them start a
  new trend baseline once; everyone else's history is unchanged.
- An explicit `--timeout` and `--baseline-timeout` now count toward
  `config_hash` and the cache key as the longest a mutant may run. `--timeout 30`
  and the default (also 30 s, but extendable up to `--baseline-timeout`) shared
  both, so a cached `survived` could be served where the mutant would time out,
  and the reverse. Projects that set `timeout`, or a `baseline_timeout` other
  than 300, re-run their cached mutants and start a new trend baseline once;
  everyone else keeps both.
- `unittest_top_level` and `unittest_cwd` no longer put the checkout's absolute
  path in the cache key, so a shared cache now hits from another checkout.
  Projects that set either re-run their cached mutants once.
- `config_hash` no longer contains the checkout's absolute path when the tests
  dir, the coverage file or a `.venv` sits in the project but outside the
  mutated directory (`src/` beside `tests/`). `fermut trend` and
  `--fail-on-regression` ignored history recorded in a checkout at another path,
  and `fermut merge` refused its shards. Projects with a `.venv` inside the
  project, or that mutate a subdirectory such as `src/`, start a new trend
  baseline once. Caches are unaffected.

## [0.11.0] - 2026-12-28

### Added
- `fermut run --watch` also watches the tests dir. Each pass refreshes an
  auto-discovered `.coverage` for the tests that changed, so the verdict cache
  re-runs only the mutants they affect. A change made while a pass is running
  cancels it and starts a new one; verdicts already reached stay cached. Saves
  that leave a file's content unchanged no longer trigger a re-run.
- `fermut cache merge -o OUT IN...` combines result caches, say one per CI
  shard, into one: interrupted runs' journals are folded in, entries that fail
  `FERMUT_CACHE_KEY` verification are dropped, and the `kill-order.json` and
  `flaky.json` beside each input are merged too.
- A [Sharing the cache](docs/guides/shared-cache.md) guide: start PR runs from
  `main`'s verdicts on GitLab CI, Jenkins, CircleCI, Azure Pipelines or any
  object store, including sharded runs and runs that time out.
- `fermut subsume --tests` reports per-test effectiveness from recorded
  kill-sets: kills, sole kills, and which tests are redundant for mutation.
  With `--coverage .coverage` it also lists tests that cover recorded code but
  kill nothing. It also computes a cover: tests to keep so every kill
  survives, and which of the rest can be deleted together (JSON: `keep`).
  With `--coverage`, the cover also keeps every line in `.coverage` that some
  test runs, including lines of files with no recorded mutant. Tests the
  recording can't vouch for are listed as unproven, not droppable (JSON:
  `unproven`): they never ran, have no kill of their own, or run a line whose
  mutant errored or timed out. It warns when covered lines are credited to no
  test (child processes).
- `fermut run --record-kill-sets` also writes `<path>.tests.json`, the test
  files' hashes, and `fermut subsume` warns when a recorded test file has been
  edited or deleted since.
- `fermut run --stryker <path>` and `fermut merge --stryker <path>` write the
  report in Stryker's `mutation-testing-elements` JSON format (schema 2), so
  any viewer for that format can browse it: file tree, source view, filters by
  status and operator. The file embeds the full source of every mutated file,
  so it is only written on request. `stryker_thresholds = { high, low }` in
  `fermut.toml` sets the score bands the viewer colours by (default 80/60).
- `fermut run --codequality <path>` and `fermut merge --codequality <path>`
  write a GitLab Code Quality report, so survived and errored mutants show in
  the merge request widget. Paths are relative to the git repository, and a
  survivor keeps its identity when code above its function moves.
- `fermut init --ci github|gitlab|jenkins` writes a PR-gate CI file:
  `.github/workflows/fermut.yml`, `.gitlab/fermut.yml` (include it from
  `.gitlab-ci.yml`) or `Jenkinsfile.fermut`. The GitLab job uploads JUnit and
  Code Quality reports. `--with-gha` still works and means `--ci github`.

### Changed
- The sharded sweep action shares one verdict cache across its shards. Each
  shard uploads its verdicts, even when it fails or is cancelled; `merge` and
  `trend` pool them with `fermut cache merge` and save the result, and every
  shard restores it next run. Before, each shard restored its own cache, or
  another shard's when its own was missing, so a sharded sweep rarely hit the
  cache and a shard-count change emptied it. `merge` and `trend` take a
  `cache-key-prefix` input, which must match the shards'.
- In `coverage` cache mode a cached kill is reused across source edits its
  killing test never runs, not only across test edits. A one-line edit in a
  helper used by 225 of pyjwt's tests now serves 369 kills from the cache
  instead of re-running them, with the same verdicts as a cold run.
- `coverage` cache mode tracks each class method on its own, not the whole
  class: editing one method re-runs only the mutants whose tests run that
  method. Changing a class's bases still reaches every method, and class
  fields still re-run everything. Caches from earlier versions miss once.
- In `coverage` cache mode a cached survivor is re-checked after a source
  edit against only the covering tests that run the edited code, instead of
  being re-run in full. When more than half its covering tests changed it
  runs in full, which is faster.
- `arg-to-none` and `positional-drop` no longer mutate `__name__` passed to
  `getLogger` or `get_logger` (`logging.getLogger(__name__)`,
  `structlog.get_logger(__name__)`). Passing `None` or nothing still returns a
  working logger, so these mutants always survived and nothing could kill them.

### Fixed
- A mutant covered by so many tests that their ids overflow the OS argument
  limit (1 MB on macOS) failed with "spawning test runner". Its selection now
  goes to pytest in an `@file`, which needs pytest 8.2 or later, or rstest.
- `--record-kill-sets` recorded a kill as `killed` even when the run then
  rejected it because the same tests fail with no mutant applied. `fermut
  subsume` credited the broken test with those kills and could report the real
  killers as redundant. Such mutants are now recorded as `error`.
- The `merge` and `trend` actions, and `sweep` with `leftovers: true`, failed
  with "No shard reports found" when only one sweep artifact existed (a single
  shard or project): download-artifact unpacks a lone match without its
  artifact-name directory. Sweep artifacts now carry their name, and the
  actions put a lone match back under it.
- A run could hang for good with every process idle: the embedded ty filter's
  own parallel work ran on fermut's worker pool, and a waiting worker could
  pick up another mutant's type check and block on a lock it already held.

## [0.10.0] - 2026-12-21

### Added
- The GitHub actions' `fermut-version` input accepts `latest`, which always
  installs the latest fermut release.
- fermut remembers tests it has seen flake (a kill that didn't happen again,
  a no-mutant re-check that failed then passed) in `.fermut/flaky.json`. A
  later kill by one of them is re-run against that test alone before it
  counts; if it passes, the mutant runs again in full and that verdict is
  reported. Kills by other tests cost nothing extra. See
  [Flaky tests](docs/reference/troubleshooting/errored-outcomes.md#flaky-tests).
- The cache audit also re-runs a sample of full cache hits (each with
  probability `--cache-audit-rate` ÷ 5, 1 % by default; not when every
  mutant in the run is a cache hit). A mutant can steer a
  test into code the unmutated run never reached, and edits there don't
  change its cache key; a fresh run that disagrees with the cached
  verdict replaces it, with a warning. The end-of-run `cache:` line
  counts the audits and disagreements. `--no-cache-audit` turns it off.
  See [Caching](docs/concepts/caching.md).
- `fermut coverage` uses rstest when the project's venv has it (or
  `runner = "rstest"`): the full rebuild runs on rstest's worker pool,
  which keeps per-test contexts, instead of a single pytest process
  (a 569-file project: 831 s → 262 s). Mutants still run under the configured
  runner. Incremental refreshes stay single-process. `auto` keeps
  pytest when the venv's pytest is older than 9. `coverage_runner`
  (`auto`, `pytest`, `rstest`) or `fermut coverage --runner` pins the tool. See [Coverage](docs/guides/coverage.md).
- `fermut ledger remove <KEY>...` and `fermut ledger prune --stale` remove
  ledger entries, so cleaning up no longer means hand-editing
  `.fermut/ledger.toml`. `prune --stale` drops the entries `fermut run`
  warns about: the mutant is now detected or no longer exists. See
  [`fermut ledger`](docs/reference/cli/ledger.md).
- A `--diff-only` or `--since` run lists the suppressions its diff adds:
  new `# fermut: ignore` markers, ledger entries, and changed `ops`,
  `skip_ops`, `exclude`, `fail_under` or `sample` settings. They show in
  the run summary, as `suppressions` in the JSON report, and in the
  Markdown report and PR comment, with the count of mutants the ledger
  excludes. See [Suppressions the diff adds](docs/guides/filters.md#suppressions-the-diff-adds).
- `fermut show <id> --apply` writes a mutant into the working tree, like
  `mutmut apply`. It refuses if the file changed at the mutant's site since
  the run.
- `fermut cache stats|why|prune`: see how the next run would serve each
  mutant from the cache (hit, killer hit, survivor delta, or miss and its
  cause), ask why one mutant misses, and drop entries for mutants that no
  longer exist. See [`fermut cache`](docs/reference/cli/cache.md).
- `[[overrides]]` in the config gives a subtree its own `operators`, `ops`
  and `skip_ops` in one run, e.g. fewer operators on legacy or generated
  code. See [Per-path overrides](docs/reference/configuration.md#per-path-overrides).
- JSON Schemas and field tables for the run report, `fermut next`,
  `fermut score` and the history log, generated from the code, on the new
  [Output schemas](docs/reference/output-schemas.md) docs page.
- `fermut migrate mutmut` explains mutmut 3's `timeout_multiplier`,
  `timeout_constant`, `max_stack_depth`, `debug` and `use_setproctitle`
  instead of reporting them as unknown keys, suggests `--parity` for a
  like-for-like comparison, and lists the lines in CI files (workflows,
  `tox.ini`, `noxfile.py`, `Makefile`, pre-commit, `.gitignore`) that still
  call mutmut, each with its fermut translation.
- The JSON report's `summary` has `skipped_by_filter`: the `skipped` count
  split by the filter that dropped each mutant. The migrate guide maps
  `mutmut-cicd-stats.json` onto it, with a jq recipe.
- The Claude Code plugin has an opt-in Stop hook (`FERMUT_STOP_HOOK=1`):
  when Claude finishes a turn with uncommitted Python changes, fermut
  mutation-tests the changed lines and, if mutants survive, hands Claude
  the list to write tests for before it stops.
- The Claude Code plugin asks you before Claude adds a `# fermut: ignore`
  marker, edits the mutant ledger, or changes a setting that drops mutants
  or lowers `fail_under` (`FERMUT_GUARD=0` turns this off). New sessions
  get a one-line summary of the last score. It also adds a
  `survivor-killer` subagent and `/fermut:check`, `/fermut:pr` and
  `/fermut:triage` commands.
- `--diff-only` and `--since` count untracked files (not gitignored) as
  changed, so a new module is mutated before it's committed.
- `fermut bug-report` writes one Markdown document for a bug report:
  version, environment, effective config, `doctor`'s checks, the files in
  `.fermut/` and the last run's summary.
- `fermut doctor --format json` prints the checks as JSON.
- The JSON report (`.fermut/last.json`, `--json`) carries `schema_version`
  and an `env` block: fermut version and build, OS, command line, runner,
  the Python the tests ran on and the versions of pytest, coverage and every
  installed pytest plugin.
- `fermut --version` names the build: the git commit it was built from
  (`-dirty` when tracked files had local changes, `unknown` outside a git
  checkout) and the ruff release the parser and embedded ty are pinned to.
  `-V` prints the first line only.
- `fermut badge` writes a Shields endpoint badge (JSON) for the mutation
  score, from `.fermut/last.json`, `--report` or `--score`. A run that
  scored nothing shows a grey `N/A`.
- Every mutant carries a `key` that survives edits elsewhere in its file:
  `file::def@offset:op:orig->repl`, the offset counted from its top-level
  `def`/`class`. `show`, `explain` and `next` print it (relative to the
  project root), the JSON report, `next`/`explain --format json` and the
  MCP `fermut_next`/`fermut_list_survivors` tools include it, and every
  command that takes a mutant id also takes its key. `run --status` and
  `run --mutant N` select by key, so mutants moved by an edit above them
  stay selected, and their new verdict replaces the old row in
  `.fermut/last.json` instead of sitting next to it.
- `fermut show` filters and formats its list: `--status` (repeatable, plus
  `uncovered` for mutants no test covers), `--file <glob>`, `--op <name>`,
  and `--format text|json|ids|tsv`. `--format ids` prints one key per line
  for `fermut run --mutant`.
- Mutant ledger: `.fermut/ledger.toml` marks mutants by key as
  `equivalent` or `accepted`, with a reason and optional author, without
  touching the source. A survived or errored mutant with an entry is
  reported as `equivalent` (source `ledger:<kind>`) and leaves the score's
  denominator; the cache keeps the real verdict. Entries whose mutant is
  gone or now killed are reported as stale. `fermut ledger add <SELECTOR>...
  --kind --reason [--author]` appends entries from the last report;
  Commands that read the report (`show`, `next`, `explain`, MCP, …) apply
  the ledger on load, so edits show without a re-run. `fermut clean` keeps
  the ledger.

### Changed
- With no `fermut-version`, an action pinned to a commit SHA installs the
  fermut release that commit carries instead of the latest release, so a
  dependabot bump of the pin also bumps fermut.
- `fermut show` (and `fermut results`) with no selector now lists every
  mutant a test could still kill: survived, timeout, error and uncovered,
  as `mutmut results` does. Before, it listed only survived and timeout.
- The report's `env.command` and `env.python`, and all of `fermut
  bug-report`, write your home directory as `~`. `--pytest-arg` values
  (bare flags like `-x` kept) and `KEY=VALUE` arguments are masked as
  `***`, so a report uploaded from CI or pasted into an issue doesn't leak
  tokens or your username.

### Fixed
- `fermut coverage` recovers when pytest-cov fails to combine its data, for
  example on a `[tool.coverage.paths]` entry with a wildcard in its first
  path. Before, it printed `Wrote .coverage` and exited 0 with no
  `.coverage` written, so later runs silently lost per-test selection. Now
  it combines the leftover data files itself, without the project's
  coverage config, and warns. It counts the run as passed when every test
  passed, despite pytest's exit 3. If that combine fails too, it exits 3 and
  names the files. See [Coverage pitfalls](docs/guides/coverage.md#pitfalls).
- `fermut score` no longer counts a survivor you marked equivalent with
  `fermut ledger add` as `newly_killed`: it is listed under the new
  `newly_excluded` instead, and `fermut trend`'s survivor diff shows it the
  same way. History entries record the ids marked equivalent
  (`excluded_ids`) for this.
- Schemata no longer leaves forked test processes running when a run ends
  early. When fermut was killed, interrupted or stopped mid-run, a child stuck
  in a hanging mutant could outlive it and spin at 100% CPU indefinitely. The
  template now kills its running children on any exit, fermut lets it do so
  before stopping it, and on Linux a child dies with its template however the
  template ends.
- `--diff-only` and `--since` no longer filter out every mutant when git
  config changes `git diff` output (`diff.mnemonicPrefix`, `diff.noprefix`,
  `color.diff = always`, an external diff tool). The
  `GIT_CONFIG_*` workaround is no longer needed.
- `--schemata`: a kill from a fork now has to fail the same tests again
  when they re-run with the mutant active; one that doesn't runs the normal way
  (reason `kill didn't reproduce`) with a warning naming the test. Forks
  share one copy of the project, so a test that briefly writes a file into
  it could break a test running at the same time in another fork (a
  `copytree` of the project) and count as a kill. The docs now say so.
- A run that was killed part-way (Ctrl+C, out of memory, a CI timeout)
  lost every verdict it had, because the cache was written only at the
  end. Each verdict is now also appended to `.fermut/cache.journal` as it
  lands, and the next run picks them up, so rerunning the same command
  resumes where the killed run stopped.
- `fermut run m.py` on a module at the project root looked for tests in
  `m.py/tests` and failed the baseline; `fermut run pkg` on a package
  without its own `tests/` did the same with `pkg/tests`. With no `tests`
  configured, fermut now looks beside a file target, then falls back to the
  project root's `tests/`. `fermut coverage` uses the same default.

## [0.9.3] - 2026-12-16

### Added
- `fermut run --mutant <SEL>` re-runs only the chosen mutants: an id, a
  def-relative id, a glob, a substring, or `N` for the N-th outcome in
  `last.json`. `--status survived` (or any status) re-runs every mutant the
  last run left in that state. Selected mutants skip the cache lookup, their
  verdicts are spliced into `.fermut/last.json` (the rest is kept), no
  history is recorded, and the output shows each changed verdict
  (`survived → killed`). `--repeat N` runs the selection N times and records
  a mutant whose verdict changes as `error`, exiting 1. MCP `fermut_run`
  takes the same selectors as `mutants`; `explain` and `next` suggest the
  command after a kill hint. With coverage, the baseline runs only the tests
  covering the selection (typer, one mutant: 146 → 4 s). The run logs each
  mutant's test command and environment; `--keep-mirror` keeps fermut's copy
  of the project to rerun it by hand.
- The JSON report records `coverage_selection`: whether the run loaded
  per-test coverage. `merge` sets it when any input did.
- `fermut score` (and MCP `fermut_score`) report `scored`, the mutants the
  latest run scored.
- `fermut coverage --subprocess` credits lines a test runs in a child
  Python process (`subprocess.run([sys.executable, ...])`,
  `python -m coverage run ...`) to that test. Without it they land in the
  shared `""` context, so fermut never selects such a test and its mutants
  can survive though the suite kills them (typer: 2 of them). Off by
  default: on typer each mutant then runs about 650 more tests, and the run
  took 8× longer. A plain child is measured with coverage.py 7.13+ (its
  `.pth` hook); a child that runs coverage itself, with any version. Later
  refreshes keep the setting until a `--full` rebuild without it.
- `--keep-output` (`keep_output = true`): the JSON report keeps the last
  lines (up to 1,500 characters) of each killing test's failure
  (`killer_output` on `killed`) and of each errored run's pytest output
  (`output` on `error`), in both normal and schemata runs (pytest). It shows
  whether a kill came from the mutant or from a test failing for its own
  reasons. Off by default, since test output can hold secrets; never cached.

### Changed
- A mutant run still starting tests at its deadline gets more time, once,
  projected from its progress, instead of counting as `timed_out`. One
  stuck in a test for half the budget is still a hang. A run still slow at
  the extended deadline is `error` ("too slow to decide"), unscored. Slow runs under load (tests starting child Pythons)
  no longer turn survivors into detected timeouts.
- The default `--timeout` (30 s) no longer caps a `--timeout-factor` budget;
  `--baseline-timeout` does. An explicit `--timeout` still caps it.
- GitHub Action (`KovantAI/fermut` and `sweep`): new `verify-baseline`
  input, off by default. `"true"` runs the unmutated suite first, so mutant
  timeouts are sized from it (3 × its time + 5 s) and a red suite
  fails the job. It helps a suite under about 8 s with hanging mutants;
  locally, without cache: more-itertools 269 → 93 s, markupsafe 34 → 12 s,
  pyjwt 47 → 34 s, same scores. A longer suite gains nothing from it.
- `--no-verify-baseline` (what the GitHub Action passes by default) no longer
  leaves every mutant on the flat `--timeout`. fermut runs the unmutated
  suite for up to `(--timeout − 5) / --timeout-factor` seconds (8.3 s at the
  defaults), the longest suite the budget can still tighten. Finished green:
  mutant timeouts, and the default `--max-memory` cap, are sized from it.
  Longer: it is stopped and mutants keep the flat `--timeout`. Red: a
  warning, and the flat `--timeout`. It never fails the run.
  `--baseline-secs` skips it. markupsafe with `--no-verify-baseline`: 0.6 s
  probe, per-mutant timeout 30 → 7 s. The warning that `--timeout-factor`
  needs the baseline is gone.
- The workflow written by `fermut init --with-gha` pins exact versions
  (the fermut release that wrote it, and `pytest-cov==7.1.0`) instead of
  installing the latest: the job holds `GH_TOKEN`.

### Fixed
- Mutants in a function's header (a parameter default, a decorator, an
  annotation) now run against the tests that call the function. That code
  runs once, at import, so per-test coverage credited its line only to
  import-time contexts, and fermut ran almost no tests on them: they
  survived even when the suite kills them. markupsafe `__init__.py`: 9 such
  survivors now killed (e.g. `splitlines(keepends=False)` `False → True`,
  `@`-decorator removal), score 62.9% → 67.3%, no verdict went the other way.
- The result cache, `--sample` and `--shard` no longer depend on where the
  repo is checked out. Cache keys and the sample/shard hashes used the
  absolute file path, so a second clone, a worktree, or a CI cache restored
  at another workspace path got 0 cache hits and a different sample for the
  same seed. They now use paths relative to the project root, and so does
  the interpreter's cache identity when the venv is inside the project.
  Existing cache entries are moved to the new keys on load; with an
  in-project `.venv` the first run after upgrading is still cold. The same
  `--sample-seed` picks a different subset once after upgrading.
- The GitHub Actions cut `report.md` in the job summary to stay under
  GitHub's 1 MiB step-summary limit. A larger summary was dropped whole,
  so big runs showed no summary at all. The full report stays in the
  run's artifacts.
- `fermut run <file.py>` no longer erases the coverage database. The stale
  check and in-run refresh measured the run's PATH instead of the tree the
  database was built from, so every other file looked deleted, the refresh
  ran pytest with `--cov=<file>`, and the re-run tests lost their coverage
  (markupsafe: 81 contexts down to 5, then a fake 23.6% score). The
  fingerprint sidecar now records the measured source, and `fermut coverage`
  rebuilds fully when asked to measure a different tree instead of refreshing
  in place.
- A config `coverage = ".coverage"` (what `fermut init` writes) is refreshed
  when stale, like an auto-discovered database. It used to be kept stale, so
  a new killing test didn't run against its mutant. A stale coverage file
  kept for any other reason now also prints a note after the summary, which
  `-q` doesn't hide.
- `fermut score` prints `N/A` and warns on stderr when the latest run scored
  nothing, instead of a bare `100.0` an agent could take for success.
- `fermut baseline` on a small project: when the default sample tests no
  mutant, it tests all of them instead of printing `N/A`.
- `fermut next` no longer warns "no coverage selection" for a run that used
  coverage and covered every line.
- `fermut migrate mutmut` rewrites combined pragmas such as
  `# pragma: no cover, no mutate` to `# fermut: ignore  # pragma: no cover`;
  they were left alone and started mutating. The marker goes first because
  fermut only reads a marker at the start of a comment.
- `fermut init` suggests `fermut coverage` and `pytest-cov` (which it needs)
  instead of a hand-written `pytest --cov` command and plain `coverage`.
- `--schemata`: a template that refuses over collection errors now names
  them (test id and the end of each error) instead of only counting them:
  pytest reports them on stdout, which the template uses to talk to fermut,
  so the reason never reached the warning.
- `--schemata`: when a schematized file breaks the template's import, that
  file is put back as the project has it and the template starts again (up to
  3 times), so only its mutants run normally instead of every mutant in the
  shard. Code that reads its own source while importing (a decorator that
  checks a function's body with `inspect.getsource`) sees every mutant's
  variant in a schematized function: one application's tool registry rejected
  an inactive `None`-argument variant, and its affected shards ran
  every mutant normally and hit `--max-time`. The end-of-run summary counts
  those mutants as "file broke the template's import".
- `fermut init --profile pr-gate`, and plain `fermut init` on a large repo,
  write an `ops` list that keeps the `minimal` profile's operators
  (`ror-equality`, `ror-const`, `bool-op-swap`, `bool-operand-drop`,
  `bool-const`). The old list named only `classic` operators, so under the
  default `minimal` profile an ordering compare got one `boundary-shift`
  mutant and an `and`/`or` condition got none.
- `fermut run <file.py>` no longer erases the coverage database. The stale
  check and in-run refresh measured the run's PATH instead of the tree the
  database was built from, so every other file looked deleted, the refresh
  ran pytest with `--cov=<file>`, and the re-run tests lost their coverage
  (markupsafe: 81 contexts down to 5, then a fake 23.6% score). The
  fingerprint sidecar now records the measured source, and `fermut coverage`
  rebuilds fully when asked to measure a different tree instead of refreshing
  in place.
- A config `coverage = ".coverage"` (what `fermut init` writes) is refreshed
  when stale, like an auto-discovered database. It used to be kept stale, so
  a new killing test didn't run against its mutant. A stale coverage file
  kept for any other reason now also prints a note after the summary, which
  `-q` doesn't hide.
- `fermut score` prints `N/A` and warns on stderr when the latest run scored
  nothing, instead of a bare `100.0` an agent could take for success.
- `fermut baseline` on a small project: when the default sample tests no
  mutant, it tests all of them instead of printing `N/A`.
- `fermut next` no longer warns "no coverage selection" for a run that used
  coverage and covered every line.
- `fermut migrate mutmut` rewrites combined pragmas such as
  `# pragma: no cover, no mutate` to `# fermut: ignore  # pragma: no cover`;
  they were left alone and started mutating. The marker goes first because
  fermut only reads a marker at the start of a comment.
- `fermut init` suggests `fermut coverage` and `pytest-cov` (which it needs)
  instead of a hand-written `pytest --cov` command and plain `coverage`.

## [0.9.2] - 2026-12-09

### Fixed
- `fermut coverage`: an incremental refresh now drops test ids pytest no
  longer collects and re-measures their test files. A parametrize id built
  from data (a glob of YAML files, an enumerated list) changes while the test
  file doesn't, so the old id stayed in the database; a mutant it covered ran
  it, pytest exited 4 (`not found`), and the mutant scored `error`. Each
  incremental refresh now runs `pytest --collect-only` once to check.
- `--max-time`: past the deadline, mutants another shard owns or no test
  covers keep their `shard`/`coverage` skip instead of becoming
  `time-budget`. The budget now skips only what would have been tested, so
  the "N mutant(s) not tested" warning and merge's never-tested count stop
  overcounting (one application shard of ~4k mutants reported 60k), and a
  leftover wave no longer queues mutants it can only skip.

## [0.9.1] - 2026-12-02

### Fixed
- `--schemata`: when the template refuses to start (e.g. `pytest exited 4
  before the test loop`), the warning now includes the tail of pytest's
  stderr — the usage error or conftest import failure that stopped it.
- `--schemata`: a test that leaves files behind in the project tree under a
  mutant no longer stops schemata for the rest of the run. fermut waits for
  running forks, puts the tree back, and keeps serving; it still stops when a
  schematized file changed or after three restores in one run.
- `--schemata`: the log line for tests that fail in a forked run with no
  mutant active now says why, grouped by the first line of each error
  (`failures: MemoryError (95), AssertionError: … (2)`).
- `--schemata` on Linux: fermut logs how much of `--max-memory` the template
  already uses. Each fork inherits the template's memory, and the cap counts
  it, so a mutant gets only what's left; under 1 GiB left is a warning.
- `--schemata`: the end-of-run summary says why mutants ran the normal way
  (`307 run normally (kill or hang not confirmed 210, outside the schema 60, …)`).
- `--schemata`: when the template dies mid-run, the warning includes its
  exit status (an OOM kill shows as SIGKILL) and the tail of its stderr.
- `--schemata`: a kill that also fails with no mutant active now names the
  tests that failed and why, instead of every test the fork ran; long test
  lists in schemata log lines stop at ten and give a count.

## [0.9.0] - 2026-11-26

### Added
- `fermut hom` runs on schemata: each pair is one case of its function's
  switch (a `--cross-function` pair, one case in each of its two functions),
  and each stage a fork of the template. `--no-schemata` turns it off; pairs
  the schema can't hold run the normal way.
- `fermut run --mutants-from <report>` runs a leftover wave: only the
  mutants a (merged) report left `skipped/time-budget` because a shard hit
  `--max-time`. `fermut merge` fills those gaps from the wave's report.
- `fermut merge --require-complete` fails when a mutant is still
  `skipped/time-budget`, so a sweep that didn't finish is never recorded as
  a full one. Without it, merge warns.

### Changed
- `fermut hom` counts a stage as a kill only on pytest exit 1 or 2, as `run`
  does. Other exits (3, 4, 5, a signal) used to count as kills; they now skip
  the pair with a warning.
- Mutants from operators the run didn't ask for (experimental, parity, and
  those outside the operator profile) no longer appear in the report as
  `skipped`. They inflated `total` and `skipped` (and the trend history) by
  roughly half on a default run; the score is unchanged. `--experimental`,
  `--parity` and `--operators` still bring them in.

### Fixed
- `fermut merge` no longer fails with "conflicting verdicts" when a shard
  hit `--max-time`. Past its deadline a shard records every remaining
  mutant as `skipped/time-budget`, including other shards' mutants, and
  merge now lets any other shard's outcome replace that skip.

## [0.8.1] - 2026-11-18

### Fixed
- Incremental `fermut coverage` no longer hands a changed `conftest.py` or
  helper module to pytest as a test file (which collected nothing and failed
  the run). A changed `conftest.py` re-measures its directory; any other
  non-test module under the tests tree re-measures the whole tree. An
  incremental re-run that collects no tests is no longer an error.

## [0.8.0] - 2026-11-17

### Added
- `unittest_top_level` and `unittest_cwd` config keys for the `unittest`
  runner: `-t` for a tests package with relative imports, and the working
  directory for tests that open files relative to it. Both apply to every
  run, the zero-test check and `--schemata`. A baseline that fails on a
  relative import now says to set `unittest_top_level`.
- `--schemata` works with `--runner rstest`, and is on by default there as
  with pytest. The template runs on rstest's vendored pytest.
- `--schemata` works with `--runner unittest` (opt-in; the default stays off
  for unittest). Each fork runs the whole suite failfast.
- Region ignore markers: `# fermut: ignore-start` … `# fermut: ignore-end`,
  and `# fermut: ignore-block`, which covers a compound statement's header
  and body, or the rest of the enclosing block when the marker is on its own
  line.
- `ignore_patterns` config key: regexes matched against source lines. A
  mutant on a matching line is dropped.
- `fermut migrate mutmut` translates mutmut 3's `do_not_mutate` to
  `exclude` and `do_not_mutate_patterns` to `ignore_patterns`, and flags
  `only_mutate` for manual review.
- `run` always writes `.fermut/last.json`, and `show`, `next`, `explain`,
  `suggest` and `autofix` read it when no report path is given.
  `fermut results` is an alias for `show`, so `mutmut results` /
  `mutmut show <id>` map to `fermut results` / `fermut show <id>`.
- MCP `fermut_coverage` tool: builds or incrementally refreshes `.coverage`,
  like `fermut coverage`, and reports a failed pytest as a tool error.
- MCP `fermut_run` and `fermut_score` take a `history_path` argument.

### Changed
- The verdict cache now keys each mutant on the code its covering tests ran,
  from the coverage DB (`cache_scope = "coverage"`, the new default). Editing
  a function re-runs only the mutants whose tests run it, in any file. An
  edit in another file that those tests call now re-runs them too, which the
  old `file` default missed. Import-time code re-runs everything: imports,
  module constants, decorators, class bodies (dataclass fields, enum
  members) and functions called while a module is imported
  (`app = create_app()`). Without coverage it acts as `file`. The first run
  after upgrading misses the whole cache.
- Cached kills and survivors are keyed on individual tests, not whole test
  files: adding or editing a test keeps every verdict that other tests in
  the same file (or `Test*` class) produced. A test still counts its file's
  imports, constants, fixtures and helpers, and a method its class's header
  and non-test methods. A file that doesn't parse counts as a whole.
- A cached survivor whose covering tests changed re-runs only the tests
  that are new or changed, not every covering test: adding a
  test for a survivor re-runs that test. The others passed before and
  are unchanged. A sample is also run against every covering test, at
  the `--cache-audit-rate`, and fermut warns when the two disagree.
  Timed-out verdicts still re-run fully.
- Schema migrations are skipped by default: Django `migrations/0001_*.py`
  in a package and Alembic `versions/*.py` next to `env.py`, shown as
  `migrations` in the skip summary. On healthchecks they were 55 % of
  `hc/api`'s mutants, 76 % surviving (score 44.2 % with them, 68.9 %
  without). `--mutate-migrations` / `mutate_migrations = true` opts back
  in. A Django project's `trend` shows the drop in mutants under the same
  config hash.
- **Breaking:** a runtime error (bad config, red baseline, git or I/O
  failure, a failed `merge` check) now exits `3` instead of `1`, so CI can
  tell a broken run from a failed gate. `1` still means the gate failed
  (survivors, `--fail-under`, `--fail-on-regression`); `2` is a usage error.
  The GitHub action fails a run that exits `3` even with `blocking: false`.
- MCP `fermut_run` appends to `.fermut/agent-history.jsonl` instead of the
  shared `.fermut/history.jsonl`, and `fermut_score` reads it, so agent
  iterations stay out of the project trend. Pass `history_path` for the old
  behavior.
- Human-readable output (`run`, `list`, `show`, `baseline`'s worst files)
  prints source paths relative to the current directory
  (`src/calculator.py:14@216`) instead of the full checkout path. Mutant ids
  and JSON reports still carry absolute paths, as does `show`'s
  single-mutant detail view.
- The unittest runner stops each mutant's run at the first failure
  (`unittest discover -f`). Verdicts don't change; a run that failed and then
  hung is now killed instead of timed out (both count as detected).

### Fixed
- `--schemata`: a kill whose test order fails with no mutant active (an
  order-dependent test that smart ordering put after one that breaks it) is
  re-run in a fork in coverage order, close to the suite's own, instead of
  falling back to a spawned run of the same order, which kept the false kill.
  fastapi (10 % sample): 8 verdicts change, all to what a natural-order run
  gives; 423 mutants served from the fork instead of 360.
- `--runner rstest`: rstest wrote its cache (`.rstest_cache/flakes.json`,
  `durations.json`) into fermut's copy of the project, so every run with a
  failing test changed the copy, fermut restored it and warned each time.
  fermut now points rstest's cache (`RSTEST_CACHE`) beside the copy, which
  also keeps mutated runs out of your own rstest flake history.
- `fermut coverage` runs pytest from the project root `fermut run` uses,
  not from the config's directory or the PATH argument. Under a
  monorepo-root config, a package's coverage was written at the monorepo root
  and `fermut run` couldn't find it, or its test ids carried the package
  prefix and every mutant errored. With no config, `fermut coverage src` ran
  pytest inside `src/`. It also puts the project on `PYTHONPATH` as `run`
  does, reads relative `--source`/`--tests` from your working directory,
  prints paths relative to it, and fails when pytest collects no tests
  instead of reporting an empty database as written.
- `--schemata` on macOS with Postgres: a user holding Kerberos tickets had
  every forked run crash when the tests connected (libpq's GSS encryption
  setup isn't fork-safe), so those mutants ran the slow way. The template now
  sets `PGGSSENCMODE=disable` unless you export it.
- `--schemata` with testcontainers: every forked run shared the session id
  testcontainers draws at import, so concurrent forks all created the same
  reaper container and all but one failed at setup, and whole slices of the
  suite were run the normal way. Each fork now gets its own session id.
- A test that fails without any mutant no longer scores kills. fermut runs
  each mutant's covering tests on their own, and a test that only passes
  after another test's setup failed there, crediting a kill to every mutant
  it covers. A kill now stands only when the same tests, in the same order,
  pass with no mutant applied; otherwise the mutant is reported as an error
  (left out of the score) and a warning names the tests. The check runs once
  per list of killing tests, on one rstest worker, and only a test failure
  (exit 1) counts against the kill: a check that can't collect the tests or
  times out leaves it standing. A check that fails is run once more, so a
  flaky test can't turn a real kill into an error, and the warning shows the
  failing run's last lines.
- `--runner rstest` without an activated venv: fermut ran the venv's `rstest`
  in its copy of the project, which has no `.venv`, so rstest found no Python
  and the baseline failed. fermut now passes that venv's interpreter with
  `--python`.
- Cached verdicts survive edits above a mutant. The cache keyed each mutant
  by its byte offset in the file, so a line added to one function, or a
  comment added above a `def`, re-ran every mutant below it, even under
  `cache_scope = "scope"`. Mutants inside a top-level `def`/`class` are now
  keyed by their position within it. The first run after upgrading
  re-runs them once.
- Python 3.14: `fermut coverage` recorded only the first test that ran each
  line. coverage.py's default 3.14 core (`sysmon`) drops the per-test
  contexts pytest-cov switches, so fermut ran too few tests per mutant and
  could report false survivors. It now sets `COVERAGE_CORE=ctrace` unless
  you set `COVERAGE_CORE` yourself (an explicit `sysmon` gets a warning).
  Coverage built by an older fermut counts as stale: `fermut coverage` and
  `fermut run` with auto-discovered coverage rebuild it. `fermut run` warns
  when a coverage database looks recorded that way (at least 10 tests, no
  line credited to two of them), and the suggested pytest-cov commands now
  set `COVERAGE_CORE=ctrace`.
- `--schemata` no longer stops forking when the app creates gitignored
  dirs on every start (flaskbb's instance and upload dirs): paths a passing
  baseline adds aren't treated as tests leaving the tree changed. flaskbb:
  0 → 1719 of 1796 mutants run from the schema.
- `fermut coverage` passes `-n0` when pytest-xdist is installed. With `-n`
  in the project's `addopts`, pytest-cov's per-test contexts crashed the
  xdist workers (`no such table: context`) and left an empty `.coverage`
  behind a "Wrote …" message.
- `fermut run path/to/module.py` (a single file) roots the ty filter at the
  file's directory. It handed ty the file as a project root, fell back to
  the subprocess checker, and could reject nearly every mutant as a type
  error (fastapi `routing.py`: 5198 of 5440, 0 tested).
- The project root is also found by `pytest.ini`, `.pytest.ini`, `tox.ini`,
  `setup.py`, or `.git`, not only `pyproject.toml` / `setup.cfg`. A Django
  app with none of the latter walked up to an unrelated ancestor, mirrored
  the wrong tree, and failed the baseline (`pytest exit 4`). Repos without
  any config marker now anchor `.fermut/` at the git root, so a cache left
  in a subdirectory by an earlier run is not reused once.
- `pytest --fermut`: a fermut run that broke after writing its report (exit
  `3`) failed the session as a gate failure (exit `1`); it now exits `3`
  (internal error), as documented.
- GitHub Action: a run that exited `3` with an all-errored report was treated
  as a gate failure, so `blocking: false` downgraded it to a warning. Exit `3`
  now always fails the job.
- `--schemata` with pytest-django on in-memory SQLite: the test database is
  created and migrated once in the template instead of in every fork
  (healthchecks: 1.5 → 0.5 s per mutant, same verdicts). Other databases and
  `django_db_setup` overrides keep the per-fork build.
- Django on Postgres/MySQL (or SQLite with `TEST.NAME`) with `--jobs > 1`:
  every worker created the same test database, the losers' tests all errored,
  and their mutants counted as killed (healthchecks: 100 % vs 81.9 % at
  `--jobs 1`). fermut now sets `TOX_PARALLEL_ENV` per worker (`fm<k>`, after
  your own value inside `tox -p`), which pytest-django appends to test DB
  names. Re-run with `--no-cache` if a cached run scored a Django project
  on such a DB with several workers.
- An explicit `.` path (`fermut run .`, `fermut list .`, `fermut hom .`, MCP
  `fermut_run` with `path: "."`) now mutates the current directory. It was
  read as "no path" and fell back to the config's `source_root`, so
  `exclude` globs written relative to the project root (`src/...`) never
  matched and excluded files were mutated. Omitting the path still uses
  `source_root`.
- `exclude` globs match whether written relative to the project root
  (`src/generated/**`) or to `source_root` (`generated/**`), whichever root
  the run walks. Before, only the walk root counted, so project-root globs
  silently excluded nothing under `source_root = "src"`.
- The rstest runner precompiles and keys its cache on the `python` beside the
  `rstest` binary it runs, not on the interpreter behind a `pytest` on `PATH`.
- On pytest 9.2+, mutants whose tests take a long string parameter holding
  the project path could be reported as errored (`pytest exit 4`) instead
  of killed or survived. pytest 9.2 ids a parameter over 100 characters by
  name instead of by value, so the id coverage recorded in the project could
  differ from the one in fermut's copy. fermut now gives such a parameter the
  id it has in the project (werkzeug from a deep checkout: 506 errored → 0).
- `fermut migrate mutmut` turned `# pragma: no mutate block` / `start` /
  `end` into one-line `# fermut: ignore` markers. Whole regions that had been
  excluded under mutmut were mutated after migrating. These now map to the
  region markers.
- `none-to-value` turned `x is None` into `x is ""`, which compiles with a
  `SyntaxWarning`. Under pytest's `filterwarnings = error` that fails the
  import, so the mutant was killed whatever the tests did (werkzeug: 54 of 149
  such kills). In `is` / `is not` comparisons it now emits `x is str()`, the
  same empty-string object without the warning. Scores on projects that turn
  warnings into errors drop to their honest value, those mutants re-run once
  (new ids), and schemata now serves them instead of falling back.
- The verdict cache ignored a `conftest.py` above the tests root (a repo-root
  one with `tests/` as the tests root), so editing a fixture there kept stale
  verdicts. Every such `conftest.py` is now part of the test fingerprint;
  caches in projects that have one re-run once.
- `fermut init` picked the `unittest` runner when pytest was installed only in
  the project's `.venv` and the venv wasn't activated. It now looks in the
  venv, as `doctor` and `run` do.
- `fermut baseline --format json` printed coverage progress and pytest's
  session output to stdout ahead of the JSON. All of `fermut coverage`'s
  output now goes to stderr.
- The MCP server's `fermut_baseline` tool wrote that same output into the
  JSON-RPC stream, which breaks MCP clients. The server now writes JSON-RPC to
  a private copy of stdout and points stdout at stderr, so nothing a tool or
  child process prints can reach the stream.

## [0.7.0] - 2026-11-04

### Added
- Monorepo aggregation: `fermut merge DIR=REPORT ...` pools several
  projects into one report with a scored-weighted score, repo-relative mutant
  paths and a per-project breakdown (`projects` in JSON and history, a table
  in Markdown/HTML). Each project keeps its own `config_hash`;
  `fermut trend --project DIR` / `--by project` show one or all projects, and
  `--fail-on-regression` also gates each project. A project that scored
  nothing fails the merge. Actions: `sweep` takes `project`, `merge`/`trend`
  take `projects`.
- **Per-mutant memory cap on Linux, macOS and Windows** (`--max-memory`, on by default). A
  runaway mutant (an endless append) used to grow until its timeout — 4–8 GB
  per process, 10–18 GB per run on markupsafe, more-itertools and trio. Each
  mutant now gets `RLIMIT_DATA` of 4 × the baseline's peak memory (at least
  2 GiB); past it Python raises `MemoryError` and the mutant counts as killed.
  Schemata children cap themselves after the fork. `--max-memory 4G` sets it,
  `--no-max-memory` / `max_memory = "0"` turn it off. macOS ignores the
  limit, so there a watchdog samples each mutant's test process every 50 ms
  and kills it past the cap. On Windows each run joins a Job Object with a
  per-process memory limit (subprocesses included), and the baseline's job
  measures the peak the default is sized from.
- **Schemata mode, on by default** with the pytest runner on Unix: every
  function-body mutant is built into one schema, and each mutant runs in a
  fork of a single pytest process that imported and collected the suite
  once, instead of in a fresh pytest. Whole runs were 1.5–3.9× faster on most
  suites tested (one application 794 s → 203 s; starlette 226 s → 116 s), with
  the same verdicts: 0 differences that held across 3 runs on 10 libraries
  and 2 application suites. Anything it can't vouch for runs the normal way:
  mutants outside function bodies or in code that ran during import or
  collection, a kill or timeout whose tests also fail or hang in a fork with
  no mutant active, a timeout before any test began, and any fork that crashes (on macOS, DNS, proxy and Kerberos
  lookups aren't fork-safe). A confirmed timeout stands without a normal
  re-run, so a hung mutant costs one timeout, not two. About 5% of survivors
  and timeouts are also re-run the normal
  way as an audit; a disagreement is logged and the normal verdict used. `--no-schemata` / `schemata = false` turn it
  off; `--schemata` / `schemata = true` make an unsupported runner or
  platform an error instead of a silent normal run. Cached verdicts are
  shared with normal runs. The schema holds only mutants that will run:
  cache hits and remembered ty rejects stay out, so a warm run after a
  small edit spawns its few misses instead of starting a template, and a
  schema with fewer than 2 mutants per worker (a small `--diff-only` run)
  skips the template.
- `--timeout-factor F` (config `timeout_factor`): size each mutant's timeout
  from the baseline run, `min(--timeout, F × baseline wall + 5 s)`, so hung
  mutants stop in seconds instead of at the flat 30 s. On by default
  (`F = 3`); `--timeout-factor 0` / `--no-timeout-factor` / `timeout_factor = 0` restores the flat
  timeout. Turning it on changes the config hash, so `fermut trend` records a
  config change and flat-timeout cache entries re-run once. With
  `F = 3`: more-itertools 314 s → 162 s, pyjwt 79 s → 59 s, jinja2
  272 s → 236 s. Verdicts unchanged except that a mutant which only makes
  the suite many times slower counts as timed out (2 of ~3,800 mutants on
  more-itertools). `--baseline-secs` supplies the suite time when fermut's
  baseline is skipped; a whole-suite `pytest --fermut` session passes its
  time.
- `pytest --fermut` narrows to the session's selection: with a path, node
  id, `-k`, `-m`, `--deselect` and similar, only the selected tests run
  against the mutants, and mutants none of them cover are skipped as
  `selection`. The summary shows the counts. Works under pytest-xdist.
- `fermut run --select-tests FILE`: restrict the run to the listed pytest
  node ids (what `pytest --fermut` passes). Such runs aren't recorded in
  history. Its baseline check runs only the selected tests, so a broken
  test outside the selection doesn't abort the run. A selection that covers
  none of the code under mutation is an error, not a vacuous N/A pass.
- `fermut autofix --triage skip|audit` and `fermut suggest --triage …`: an
  LLM equivalence judge triages each survivor before a test is generated
  (one extra, cached call). With `skip`, a survivor judged equivalent gets
  no test (autofix outcome `likely-equivalent`) and a suggested
  `# fermut: ignore[...]` marker; for the others, the judge's explanation of
  the behavioural difference goes into the generation prompt. `audit`
  still generates for every survivor and reports how many judged-equivalent
  ones were killed anyway. Off by default; the mutation score never
  changes.
- Errors that can mean fermut guessed wrong about a project (a baseline that
  fails only under fermut, merge conflicts between shards of one config,
  coverage paths all outside the project root) and any panic now point to
  the GitHub issue tracker.
- Worker mirrors are precompiled to checked-hash `.pyc` (PEP 552), so each
  mutant's process loads untouched project modules instead of recompiling
  them. The mutated file always misses its hash and compiles from source.
- `fermut doctor` warns when under 80% of the venv's `site-packages` is
  precompiled (uncompiled dependencies recompile on every mutant spawn) and
  prints the `compileall` fix.

### Changed
- The worker mirror keeps hidden directories other than known junk (`.git`,
  `.venv`, `.pytest_cache`, `.claude`, …), so tests reading scripts or
  fixtures from `.github` or `.data` now find them. Such directories also
  count toward the test-tree hash.
- **`minimal` is the default operator profile.** Ordering compares and
  `and`/`or` used as a condition now get the mutants no other mutant
  subsumes (`a < b` → `<=`, `!=`, `False`) instead of the easily killed swaps
  (`>`, `>=`, `and` ↔ `or`). Expect scores to drop where a suite never tries
  one kind of input; mutant counts rise 0.3–6%. The switch shows in
  `fermut trend` as a config change, not a regression. The subsumption gate
  found 0 violations on 366 fully checked sites across 13 repos, 23 of
  them comparing numpy or pandas values. Set
  `operators = "classic"` (or `--operators classic`) to keep the old
  operators.
- **A run where every mutant is a cache hit skips the baseline suite run.**
  Nothing will be tested, so there's nothing for a red suite to falsify; the
  run reuses the cached verdicts and finishes without running any tests
  (typer 74 s → 3 s, pyjwt 0.3 s). Runs with `--deselect`/`-k`/`-m` narrowing
  skip it too: the last baseline's deselection is stored in the cache, keyed
  on the pytest arguments, config files and the tests tree. Any mutant that
  still needs running brings the baseline check back.

### Deprecated
- Operator profile name `default`: it now means `classic` and warns. It will
  be removed in a later release.

### Fixed
- A mutant that raises `KeyboardInterrupt` inside a test is a kill under
  schemata, as it is in a normal run (pytest exits 2, interrupted).
- `PositionalDrop` no longer shrinks a two-element tuple to a lone starred
  element (`(a, *b)` → `(*b)`), which didn't parse.
- A mutant that makes importing the package raise `SystemExit` (flipping an
  `if __name__ == "__main__": main()` guard) scored `error` on pytest 8+:
  collection doesn't catch it, so pytest reports an internal error and exits
  3. fermut's reporter now records internal errors and whether they ran
  through project code; those (with a green baseline, the mutant's doing)
  score killed, with or without the reporter. A crash in pytest or a
  third-party plugin stays an error. trio: last exit-3 error gone.
- On pytest 9.2, a mutant that breaks the import of a package a `-p` plugin
  loads (trio's `-p trio._tests.pytest_plugin`) scored `error` (`pytest exit
  3: internal error`): pytest 9.2 reports the failed plugin load and exits 3
  before fermut's reporter starts. fermut now re-collects once on exit 3 and
  scores it killed when the traceback runs through project code. On trio, 75
  of 76 such errors became kills.
- Tests that write under `~` no longer cause false kills. typer's app-dir
  tests create and remove a directory under the real `HOME`; parallel workers
  failed each other's runs, and each failure counted as a kill. fermut now
  gives every worker, and every schemata fork, a private, empty `HOME` (and
  `XDG_*` dirs), which also keeps tests out of your real home.
  `--no-private-home` / `private_home = false` keeps the real home for suites
  that need it (a red baseline says so). Cached verdicts from shared-home
  runs are not reused; history hashes are unchanged.
- Verdicts no longer depend on Python's random string hash seed. fermut now
  pins `PYTHONHASHSEED` (a fixed value, or the one you export) for the
  baseline, every mutant run and the schemata template, so a mutant whose
  effect depends on set or dict iteration order (starlette `schemas.py:77`)
  gets the same verdict every run, in a fork or not. `PYTHONHASHSEED=random`
  opts out. Cached verdicts from random-seed runs are not reused; history
  hashes are unchanged.
- The verdict cache keyed the interpreter by how its path was spelled, so
  the same venv reached through an activated `VIRTUAL_ENV`, through `PATH`
  only, or as `x/../.venv` used three separate caches that evicted each
  other, and every run after a switch re-ran everything (typer: ~150 s
  instead of ~60 s). The key now names the interpreter actually used (pytest's
  shebang when `--python` isn't set), by its canonical directory and target.
  Existing cache entries are invalidated once.
- Schemata no longer refuses the template over a third-party daemon thread
  started at import (sqlmesh's analytics flusher made every mutant of one
  application run the normal way: 790 s instead of 233 s). Threads running project
  code, non-daemon threads and threads whose code can't be found still refuse
  it, and the message now names each thread's code.
- Mutants covered only by tests pytest deselects (`--deselect`, `-k`, `-m`
  in `--pytest-arg` or `addopts`) ran with no tests and scored `error`
  (pytest exit 5). The baseline now reports what pytest deselected, and those
  mutants are skipped as `selection`, like `--select-tests`. On werkzeug with
  `--deselect=tests/test_serving.py`, 32 errored mutants are now skipped.
- Mutants whose selected tests are parametrized with an absolute path
  (e.g. werkzeug's `test_from_directory[/repo/tests/res/test.txt]`) were
  scored `error` (pytest exit 4): fermut runs in a copy of the project, where
  pytest names those tests with the copy's path. Node ids are now rewritten
  into the copy and mapped back in results. On werkzeug 124 errored mutants
  now get verdicts.
- False kills from parallel pytest runs sharing one temp root
  (`$TMPDIR/pytest-of-$USER`): their cleanup races, and under
  `filterwarnings = error` the resulting warning fails the run. Each worker
  now has its own root (`PYTEST_DEBUG_TEMPROOT`). A `tmp_path`-heavy project
  saw 13–21 false kills per run (2–3% of mutants), varying run to run. The
  baseline runs under the same root, so a suite that depends on the length of
  its `tmp_path` (typer wraps it at 80 columns) now fails the baseline instead
  of failing every mutant run that selects those tests: on typer 147 of 1205
  kills came from 5 such tests.
- Uneven worker load: mutants were split into fixed contiguous ranges per
  worker, so a range of slow mutants could leave one pytest running alone
  for most of the run. Each mutant is now scheduled on its own. A full
  more-itertools run dropped from ~515 s to ~310 s and a narrowed pyjwt run
  from 128 s to 48 s, with the same scores.

## [0.6.1] - 2026-10-21

### Added
- A timed-out mutant names the test it hung in (`hung_in` in the JSON
  report, and in the console, Markdown, HTML and GitHub annotation output).
  Needs the pytest reporter plugin (on by default).
- Per-mutant timing in the JSON report: `duration_ms` (wall time) on every
  outcome that ran a test, plus `test_ms` (time inside tests) from the pytest
  reporter plugin.
- `fermut merge --expect-shards N` and `--max-errored N`. Sharded reports
  now record their slice (`"shard": {"index", "total"}`), so merge refuses
  mixed shard counts and a missing shard index even without the flag.
- Mutation-score badge for the pytest plugin, published weekly by the
  `Mutation (pytest plugin)` workflow.

### Changed
- `fermut coverage` records import-time lines (module-level code, decorators,
  class bodies, default arguments) under `<test module>|collect`, so their
  mutants are tested instead of skipped as uncovered. On more-itertools this
  scores 496 previously skipped mutants. Expect scores to move. An existing
  `.coverage` is rebuilt in full once.
- `fermut merge --history` refuses to write an entry for a merge that scored
  no mutants (N/A), instead of recording a vacuous 100%.
- `KovantAI/fermut/trend` persists the history on a `fermut-history`
  orphan branch (one file per run under `entries/`) instead of the Actions
  cache, which evicted it after 7 days unused. The job now needs
  `permissions: contents: write`. New `history-branch` and `token` inputs
  replace `history-cache` and `cache-key-prefix`.

### Fixed
- Mutant replacements no longer fuse with an adjacent keyword or name
  (`if~x` → `ifnot (~x)`, `return~x` → `returnNone`), which produced
  unparseable mutants (#162).
- Report JSON serializes the minimal-profile operators under their CLI names
  (`ror-equality`, `ror-const`, `bool-const`); reports using the old names
  still load (#162).
- Programs (`pytest`, `rstest`, `--python`) are resolved against `PATH`
  before changing into the mirror, so a relative `PATH` entry no longer
  misses (#162).
- Mirror paths are canonicalized, so pytest node ids no longer leak the
  macOS `/var` → `/private/var` temp path (#162).
- The mirror copies in-place compiled extensions (`*.so`, `*.pyd`) even when
  gitignored; previously pytest could exit 4 on node ids parametrized on the
  extension (#162).
- A file deleted mid-copy (a filter's temp file) no longer fails the mirror
  build (#162).
- `--record-kill-sets` reads failures from the reporter plugin when it
  loaded, falling back to the `-rfE` summary (#162).
- The GitHub Action no longer passes `--coverage .coverage` when the caller
  supplies `--no-coverage` (#163).

## [0.6.0] - 2026-10-20

### Added
- `pytest --fermut`: a pytest plugin (`pytest11` entry point) that runs
  mutation testing from the pytest command line after a green session,
  prints the score and top survivors, and fails the session on a failed
  gate (#132).
- A result reporter plugin is loaded into every per-mutant pytest/rstest run
  to record the killing test and tell an import-breaking mutant apart from
  a stale node id. `--no-pytest-plugin` turns it off (#132).
- `fermut subsume`: finds dominator mutants from a `--record-kill-sets` run,
  reports the dominator score, and writes `.fermut/dominators.json`.
  `fermut run --only-dominators` (experimental) runs only those mutants and
  infers the kills they imply; `--audit-inferred` re-checks a sample of them
  (#134).
- `fermut run --record-kill-sets` (experimental): writes each mutant's full
  kill-set as JSONL (#127, #134).
- `fermut hom` (experimental): searches for strongly-subsuming second-order
  mutants (#127).
- `KovantAI/fermut/trend` GitHub Action for recording and gating
  mutation-score history (#129).
- `clippy.toml` pinning clippy's MSRV to 1.83, matching `rust-version`.
- `deny.toml` + a `cargo-deny` CI job auditing dependency advisories,
  licenses, bans, and sources (#80).
- OSV scanner in CI, pinned CI requirements, coverage and OpenSSF badges
  (#151, #152, #156).
- This changelog.
- A `cargo-fuzz` target (`fuzz/`) for mutant generation, run on PRs via
  ClusterFuzzLite. It checks that the visitor never panics and that every
  mutant range is in bounds, aligned to UTF-8 boundaries, matches `original`,
  and splices back into Python that parses.
- An `embedded-ty` cargo feature, on by default. The fuzz build turns it off;
  without it, the `ty` filter uses the subprocess path.

### Changed
- Statements that are only a plain string or bytes literal (e.g. attribute
  docstrings) are never mutated, at any position or nesting depth, not just
  leading docstrings (#135).
- Bumped the ruff git dependency (#147).
- Documentation restructured and moved to a new docs toolchain (#149, #158).

### Fixed
- Binary/boolean operator mutants could target the wrong lexeme in a node,
  hiding real mutants and emitting duplicate or equivalent ones (#131).
- `fermut coverage` handles branch coverage (`arc` table) and no longer lets
  mutants spill over onto lines they don't cover (#133).
- `fermut coverage --output` with a relative path resolved differently for
  pytest and fermut (#130).
- A missing import in the mutator (#148).
- The GitHub Actions now cache `kill-order.json`, so smart test ordering
  works in CI (#150).

## [0.5.0] - 2026-10-06

### Added
- `KovantAI/fermut` GitHub Action, with `sweep` and `merge` sub-actions
  (#122).
- fermut's Claude Code skills are exposed for installation (#119).

### Fixed
- An import-breaking mutant under node-id selection (pytest exit 4) is
  scored as killed, not as an error (#123).
- Coverage pruning of deleted and renamed sources, and of test folders
  (#124, #125, #126).
- Redundant imports and incorrect test discovery (#120).
- Dead code and public API cleanup (#121).

## [0.4.1] - 2026-09-10

### Fixed
- Windows release build in CI (#96).

## [0.4.0] - 2026-09-10

### Added
- `fermut coverage`: builds per-test coverage for fermut (#62).
- Smart test ordering: historical killers run first, and pytest `-x`
  short-circuits (#60). A coverage-based prior covers runs with no history
  yet (#63).
- `--max-time` wall-clock limit on the testing phase (#58).
- More mutation operators (#59).
- Trivial Compiler Equivalence filter: mutants that compile to the same
  bytecode as the original are dropped before any test runs (#79).

### Changed
- unittest runner brought to parity with pytest (#75, #92).
- Pytest exit codes mapped explicitly to mutant outcomes (#74).
- Performance work and a large internal refactor into subcommand modules
  (#83, #84, #85, #86, #90, #91, #93).

### Fixed
- Cache concurrency issues (#88).
- Windows double counting and other Windows bugs (#73, #89).
- Asymmetric filters (#76).
- `fermut doctor` path resolution and coverage handling (#61, #94).

## [0.3.0] - 2026-08-31

Baseline release. Earlier history is recorded in the git log and release notes.

[Unreleased]: https://github.com/KovantAI/fermut/compare/v0.12.0...HEAD
[0.12.0]: https://github.com/KovantAI/fermut/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/KovantAI/fermut/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/KovantAI/fermut/compare/v0.9.3...v0.10.0
[0.9.3]: https://github.com/KovantAI/fermut/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/KovantAI/fermut/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/KovantAI/fermut/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/KovantAI/fermut/compare/v0.8.1...v0.9.0
[0.8.1]: https://github.com/KovantAI/fermut/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/KovantAI/fermut/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/KovantAI/fermut/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/KovantAI/fermut/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/KovantAI/fermut/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/KovantAI/fermut/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/KovantAI/fermut/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/KovantAI/fermut/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/KovantAI/fermut/releases/tag/v0.3.0
