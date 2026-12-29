# Features

A short tour of what fermut can do. Each item links to the dedicated
guide or reference page.

> **Already installed and want to run something?** Skip to
> **[First steps](first-steps.md)**. This page is a feature catalogue,
> not a tutorial.

## Mutation testing core

- **30 stable operators + 8 experimental.** Arithmetic / compare /
  boundary / boolean / constant / return-value-to-none / slice / sentinel /
  decorator / and more. See the **[Operators reference](../reference/operators/index.md)**.
- **Inline ignore markers.** `# fermut: ignore[op-name]` on a line
  drops one or all operators from that line. Useful for
  known-equivalent mutants.
- **Mutant ledger.** `fermut ledger add` marks a mutant equivalent or
  accepted in `.fermut/ledger.toml`, without touching the source. See
  **[`fermut ledger`](../reference/cli/ledger.md)**.
- **Per-path overrides.** Different operators for legacy or generated code. See
  **[Configuration](../reference/configuration.md#per-path-overrides)**.
- **Dominator score.** `fermut subsume` finds the few mutants whose kills imply
  the rest. See **[`fermut subsume`](../reference/cli/subsume.md)**.
- **Docstring auto-skip.** Docstrings and other bare string
  statements (e.g. attribute docstrings) are never mutated.

## Speed

- **Native-Rust mutator.** Mutation generation runs on
  [`ruff_python_parser`](https://github.com/astral-sh/ruff), not a
  Python AST walker.
- **Schemata.** On by default with the pytest and rstest runners on Unix: one pytest
  process imports and collects your suite once, and each mutant runs in a
  fork of it instead of a fresh pytest. 1.5–3.9× faster whole runs on most
  suites tested, with the same verdicts; anything it can't vouch for runs the
  normal way. See **[Schemata](../reference/cli/run-schemata.md)**.
- **`ty` pre-filter.** Type-invalid mutants are dropped via
  [`ty`](https://github.com/astral-sh/ty) before they cost a pytest
  invocation. Removed about 30–40% of covered mutants across 9 benchmarked
  libraries ([benchmarks](../reference/benchmarks.md#ty-filter)).
- **Per-mutant result cache.** Keyed on `(mutant.id, ast_hash(file), scope)`.
  With coverage (the default `cache_scope = "coverage"`), editing a
  function re-runs only the mutants whose covering tests ran it, in any
  file; editing import-time code (imports, module constants, decorators)
  re-runs everything. Without coverage, a code edit re-runs the whole
  file's mutants. The hash is AST-structural, so whitespace and comment
  edits keep it; the cache locates each mutant by its offset within its
  function, so such an edit re-runs only mutants below it in the same
  function (or below it at module level). `scope` covers the run-shape inputs that change the
  outcome without changing the AST: runner kind (schemata on or off shares
  it), timeout, hypothesis
  seed, pytest args, and the per-mutant test selection set when
  coverage-driven selection is on. See **[Caching](../concepts/caching.md)**.
- **`--shard i/n`.** Zero-coordination CI matrix parallelism.
- **`--watch`.** Re-runs on every `.py` change to sources or tests,
  refreshing coverage and cancelling a pass a newer save made stale.

## CI integration

- **GitHub Action.** PR gate, sharded sweep, merge and trend as four packaged
  actions. See **[GitHub Action](../guides/github-action.md)**; for other
  systems, **[GitLab CI and Jenkins](../guides/ci-gitlab-jenkins.md)**.
- **`pytest --fermut`.** Runs fermut after a green pytest session. See
  **[pytest plugin](../guides/pytest-plugin.md)**.
- **`--diff-only`.** Restrict to lines changed vs. a base ref. Right
  default for PR-time gates.
- **`--coverage`.** Per-mutant test selection from coverage.py's native
  `.coverage` SQLite DB (auto-discovered at the project root, or a JSON
  export) via its per-test contexts. Big wall-clock win.
- **Sticky PR comments.** `fermut pr-comment` posts a Markdown report
  and updates the **same comment** across re-runs instead of stacking.
- **JUnit / JSON / HTML / Markdown reports.** Stable JSON shapes, GHA
  annotations, self-contained HTML.
- **Curated profiles.** `pr-gate`, `nightly`, `local`, `library`.
  See **[Rolling out to a team](../guides/projects.md)**.

## Migrating from another tool

- **`fermut migrate mutmut`** — translates `[tool.mutmut]` /
  `setup.cfg`, rewrites `# pragma: no mutate` → `# fermut: ignore`,
  prints "manual review" for unmapped keys. See
  **[Migrate from mutmut](../guides/migrate-from-mutmut.md)**.
- **`fermut migrate cosmic-ray`** — translates `cosmic-ray.toml`,
  flags celery / interceptors / `excluded-modules` for manual review.
  See **[Migrate from cosmic-ray](../guides/migrate-from-cosmic-ray.md)**.

## Determinism

- **Pinnable Hypothesis seed.** Same commit → same survivors, given a
  pinned seed and a stable test environment.
- **Deterministic `--sample`.** Reproducible across runs.
- **Content-hash cache keys.** No silent cache poisoning when files
  change.

## Observability

- **`fermut baseline`.** Line coverage next to the mutation score, a grade and
  the worst files. See **[`fermut baseline`](../reference/cli/baseline.md)**.
- **`fermut dashboard`.** One HTML file with the score trend and current
  survivors. See **[`fermut dashboard`](../reference/cli/dashboard.md)**.
- **`fermut badge`.** A Shields badge for the score. See
  **[`fermut badge`](../reference/cli/badge.md)**.
- **Run history.** Every run appends a line to
  `.fermut/history.jsonl`. See **[Trends](../guides/trends.md)**.
- **`fermut trend`.** Sparkline + delta table of mutation score over
  time.
- **`fermut score`.** One-shot agent reward signal — latest score, delta
  vs a baseline run, and the new-survivor / newly-killed diff as JSON.
- **`fermut next`.** Ranks survivors by cluster leverage + kill-ease and
  names the single best mutant to write a killing test for next. `--max-tokens`
  fits the ranked list into an agent's context-window budget.
- **`fermut autofix`.** Generates a killing test, verifies it kills the
  mutant *and* keeps the suite green, and keeps only proven tests — reverting
  the rest. Mutation score from diagnostic to auto-remediation.
- **`fermut doctor`.** Environment check; one-line remediation per
  failure.

## Agent-friendly

fermut is designed to run inside an AI coding agent's inner loop —
stable JSON, cache-friendly, deterministic, score-delta as reward
signal. See **[Coding agents](../guides/coding-agents.md)**.

- **`fermut mcp`.** Native [Model Context Protocol](https://modelcontextprotocol.io)
  server over stdio — agents call `fermut_doctor`, `fermut_baseline`,
  `fermut_run`, `fermut_next`, `fermut_explain`, `fermut_score`,
  `fermut_list_survivors`, `fermut_coverage` as tools instead of shelling out. See
  **[Coding agents → MCP](../guides/coding-agents.md#mcp-server)**.

## Reference quick links

- **[CLI](../reference/cli/index.md)** — every subcommand and flag.
- **[Configuration](../reference/configuration.md)** — every TOML key.
- **[Environment variables](../reference/environment-variables.md)**.
- **[Benchmarks](../reference/benchmarks.md)**.
