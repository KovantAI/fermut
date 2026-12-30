# Projects

> **Skip on first read.** This page documents fermut's project model
> for monorepos, non-standard layouts, and namespace packages. If
> you're new and your repo has a single `pyproject.toml` with `src/`
> and `tests/` at the root, `fermut init` auto-detects everything
> and you don't need this page. Come back when `init` doesn't pick
> the layout you expected.

A **fermut project** is a Python codebase fermut runs against — the
unit of mutation testing. It's the same concept as a "project" in
pip / uv / poetry, but with one extra requirement: fermut needs to
know where the source lives, where the tests live, and where to
write its own state.

This page covers what makes a project, how fermut discovers it, and
the layout fermut expects. For the task-side ("how do I roll fermut
out across a project?"), see
**[Rolling out to a team](../guides/projects.md)**.

## What counts as a project

Any directory containing one of:

- **`pyproject.toml`** (preferred — modern Python projects).
- **`setup.cfg`**, **`setup.py`** (legacy packaging).
- **`pytest.ini`**, **`.pytest.ini`**, **`tox.ini`** (test config, common
  in Django apps without packaging metadata).
- **`.git`** (the repo root, so the walk never leaves the repository).

…is treated as a project root. fermut walks **up** from the path you
pass on the CLI, nearest ancestor first, and stops at the first
match. That directory becomes the project root for the rest of the
run.

```
my-monorepo/
├── pyproject.toml           ← repo-wide project root
├── packages/
│   ├── auth/
│   │   ├── pyproject.toml   ← inner project root (auth)
│   │   ├── src/
│   │   └── tests/
│   └── billing/
│       ├── pyproject.toml   ← inner project root (billing)
│       ├── src/
│       └── tests/
```

Running `fermut run packages/auth/src/` resolves to
`packages/auth/` as the root (nearest ancestor with
`pyproject.toml`). Per-package configs let each package have its
own `fermut.toml`, ops allowlist, profile, etc.

## What a project carries

Once resolved, the project root anchors three things:

| Slot                | Default                                       | Override                                                |
|---------------------|-----------------------------------------------|---------------------------------------------------------|
| **Source root**     | `<root>/src` if present, else `<root>`         | `source_root = "..."` (or a list) in `fermut.toml`, or CLI `PATH`s.  |
| **Tests directory** | `<root>/tests`                                 | `tests = "..."` (or a list) in `fermut.toml`, or `--tests`. |
| **State directory** | `<root>/.fermut/`                              | `--cache-path`, `--history-path` (CLI or config keys).  |

`fermut init` runs this detection and writes a `fermut.toml` tuned
to what it sees. Re-run with `--force` to overwrite.

## The `.fermut/` directory

Every project gets a `.fermut/` directory at the root. The two that
matter for sharing state:

- **`cache.json`** — content-hashed result cache. See
  **[Caching](caching.md)**.
- **`history.jsonl`** — append-only run log. See
  **[Trends](../guides/trends.md)**.

fermut also keeps local helpers there: `kill-order.json` (smart test
ordering), `ty-cache.json` (ty pre-filter), and, when you use those
features, `dominators.json` (`fermut subsume`) and `llm-cache.json`
(LLM-backed `explain`/`suggest`/`autofix`).

The common pattern is **gitignore `cache.json`, commit `history.jsonl`**: the
trend log persists across machines, and the cache doesn't fight CI's
`actions/cache`. Gitignoring both also works, if each environment should keep
its own.

Don't commit `cache.json` where CI gates on the score: anyone who can open a PR
could edit it and mark a survivor as killed. To share verdicts, let CI publish
the cache from `main` and sign it with `FERMUT_CACHE_KEY`; see
[Sharing the cache](../guides/shared-cache.md#security).

## Project layout assumptions

fermut works best when the project follows one of two common
shapes:

**Src layout** (preferred):

```
my-project/
├── pyproject.toml
├── fermut.toml
├── src/
│   └── my_project/
│       └── ...
└── tests/
    └── test_*.py
```

**Flat layout**:

```
my-project/
├── pyproject.toml
├── fermut.toml
├── my_project/
│   └── ...
└── tests/
    └── test_*.py
```

`fermut init` auto-detects which layout you're on by checking for a
`src/` directory. Override with `source_root` if your layout is
unusual.

## Project size and the auto profile

`fermut init` counts the `.py` files under the source root and
classifies the project as **Small** (≤ 50 files), **Medium**
(51–500), or **Large** (> 500). The classification feeds the
default profile choice when you don't pass `--profile` explicitly.
See **[Configuration](configuration.md#profiles)** for the profile
catalogue.

## Multiple projects in one repo

Each project root is independent — its own `fermut.toml`, its own
`.fermut/`, its own history. Run them separately:

```sh
fermut run packages/auth/src/
fermut run packages/billing/src/
```

Or wire each one as its own CI job.

### One score across projects

`fermut merge` pools several projects' reports into one when each input
is prefixed with its project's repo-relative root:

```sh
fermut merge \
  packages/auth=auth-shard-1.json packages/auth=auth-shard-2.json \
  packages/billing=billing.json \
  --markdown agg.md --history agg-entry.json
```

- **Each project merges on its own first**, so shard checks,
  `--expect-shards` and config agreement apply per project.
- **The score is pooled**, `Σ detected / Σ scored`: a 9/10 project and a
  1/90 project pool to 10%, not the 50% mean.
- **Paths become repo-relative** (`packages/auth/src/...`), so the same
  file name in two projects never collides.
- **A breakdown** (`projects` in JSON, a table in Markdown and HTML)
  lists each project's score, worst first.
- **A project with nothing scored fails the merge**: its N/A would
  otherwise hide inside the pooled score.

The pooled `config_hash` hashes every project's own hash, so changing one
project's config, or adding a project, re-baselines the combined trend.
Each project keeps its own hash in the history entry, so `fermut trend
--project packages/auth` and the per-project regression gate stay
comparable when another project's config changes. In CI, use the
[`project` / `projects` inputs](../guides/github-action.md#monorepo).

## Where next

- **[Rolling out to a team](../guides/projects.md)** — the
  human-facing rollout playbook.
- **[Configuration](configuration.md)** — file vs CLI vs profile,
  precedence rules.
- **[`fermut init`](../reference/cli/init.md)** — what `init`
  detects and writes.
