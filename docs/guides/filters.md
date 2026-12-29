# Filters

The filter chain is what makes fermut fast. Every mutant runs through
a stack of cheap checks before any pytest invocation. This guide
covers the practical use of each filter — when to enable, what to
expect, where it lives in config.

The order (cheap → expensive) is fixed:

```
experimental → migrations → parity → profile → operator allow/deny → shard → sample → diff-only/since → coverage → selection → ruff → ty → tce
```

`selection` only runs under `--select-tests` (the pytest plugin): it
skips mutants that only tests outside the selection cover.
`shard` only runs when `--shard i/n` is set (CI matrix split); it
partitions the surviving mutants by id hash so each worker handles
a disjoint slice. Paths excluded via `--exclude` / `exclude = [...]`
are pruned **before** the chain — they never enter the filter
pipeline.

See **[Mutation testing → the filter chain](../concepts/mutation-testing.md#the-filter-chain)**
for the conceptual model.

## `--ops` and `--skip-ops`

Allowlist + denylist for operators. `--skip-ops` wins over `--ops`.

```sh
# Start narrow; widen as score climbs. This skips ==/!=/is/in and
# and/or (add compare-op-swap and the bool-* ops to cover them).
fermut run src/ --ops arith-op-swap,boundary-shift,ror-equality,ror-const

# Everything except a noisy operator.
fermut run src/ --skip-ops number-shift
```

Config:

```toml
ops = ["arith-op-swap", "boundary-shift", "ror-equality", "ror-const"]
skip_ops = ["number-shift"]
```

Useful when:

- You're **starting small** and want to grow the set as tests
  improve.
- One operator generates high false-positive noise (e.g.
  `string-sentinel` on internal sentinel strings).
- You're targeting a class of bug (auth → `boundary-shift` +
  `ror-equality` + `ror-const`).

`--ops` applies on top of the [operator profile](../reference/operators/profiles.md).
Under the default `minimal` profile, ordering compares (`<`, `<=`, …)
emit only `boundary-shift`, `ror-equality` and `ror-const`, and `and` /
`or` in a condition emit `bool-operand-drop` and `bool-const`;
`compare-op-swap` and `bool-op-swap` fire only where the profile
doesn't model the site (`==`, `is`, `in`, a boolean used as a value).
An allowlist naming only the `classic` operators silently drops those
dominators.

See the **[operators catalogue](../reference/operators/index.md)** for
every available name.

## `--experimental`

Enables the eight experimental operators (`exp:exception-class-swap`,
`exp:bare-except`, `exp:zero-iteration-for-loop`,
`exp:one-iteration-for-loop`, `exp:raise-from-drop`,
`exp:numeric-type-swap`, `exp:optional-type-drop`,
`exp:container-type-swap`). Off by default — they tend to
produce equivalent mutants or behavior the test suite can't usefully
distinguish.

```sh
fermut run src/ --experimental
```

The `nightly` profile enables these; the others don't.

## `--diff-only`

Restrict mutants to lines changed vs. a base ref. **The right
default for PR gates.**

```sh
fermut run src/ --diff-only main
fermut run src/ --diff-only origin/${{ github.base_ref }}
```

Config:

```toml
diff_only = "main"
```

`--diff-only` resolves the merge base of `base` and `HEAD`, then diffs
that commit against the **working tree** (`git diff <merge-base>`). It
scopes to every line this branch changed since it forked from `base` —
committed **and** uncommitted edits — unaffected by `base` advancing
after the fork. Untracked files count as
changed throughout, unless they are gitignored.

If `base` doesn't exist as a local ref but `origin/<base>` does (a CI PR
checkout has no local `main`), fermut uses `origin/<base>`.

The merge base must be resolvable: on a shallow clone (`actions/checkout`
default `fetch-depth: 1`) fermut exits with an error rather than running
zero mutants. Use `fetch-depth: 0` in CI.

## `--since`

For "what's changed since I last ran fermut?" or "test against a
specific tag":

```sh
fermut run src/ --since v1.2.0
fermut run src/ --since HEAD~10
fermut run src/ --since abc123
fermut run src/ --since 2026-05-01
fermut run src/ --since '1 week ago'
```

`SPEC` is resolved as a git ref first, then (on failure) as a date
that `git log --before=<SPEC>` accepts.

`--since` is a two-dot diff (`git diff <spec>`) against the working
tree, so uncommitted edits are included — same as `--diff-only`. The
difference is the anchor: `--since` is a fixed point (commit or date),
`--diff-only` is the fork point from a branch.

`--diff-only` and `--since` are mutually exclusive on the command line.
A CLI scope replaces the config's: `--since HEAD` works on a config that
sets `diff_only = "main"`, and `--diff-only` overrides a config `since`.
Setting both keys in the config is an error.

### Suppressions the diff adds

A `--diff-only` or `--since` run also lists what the diff adds that can
raise the score without a test: `# fermut: ignore` markers, entries in
`.fermut/ledger.toml`, and changes to `ops`, `skip_ops`, `operators`,
`include`, `exclude`, `ignore_patterns`, `custom_ops`, `fail_under` or `sample`
(also inside `[[overrides]]`) in `fermut.toml` or `[tool.fermut]`. The list goes to
stderr, to `suppressions` in the JSON report and to a *Suppressions*
section in the Markdown report, so `fermut pr-comment` shows it to the
reviewer whoever made the change. That section also counts the mutants the
ledger excludes. Files not yet committed or staged are not checked.

## `--include`

Mutate only the files matching a glob, to start with one part of a codebase
or keep a run to the code that matters. Needs a fermut release newer than
0.11.0.

```sh
fermut run src/ --include 'src/api/**' --include 'src/billing.py'
```

Config:

```toml
include = ["src/api/**", "src/billing.py"]
```

Globs are relative to a source root or to the project root, and a directory
covers everything below it. `exclude` then removes files from what `include`
keeps. The config list also limits files named on the command line:
`fermut run src/db.py` mutates nothing here. CLI `--include` replaces the
config list. fermut warns when `include` leaves no mutants.

## `--exclude`

Prune files from mutation collection entirely. Patterns are globs
matched against paths relative to a source root or to the project root.
Excluded files never reach the filter chain, so this is cheaper
than skipping mutants downstream.

```sh
fermut run src/ \
    --exclude 'tests/integration/**' \
    --exclude 'vendor/**'
```

Config:

```toml
exclude = ["tests/integration/**", "vendor/**"]
```

CLI `--exclude` (when passed at least once) replaces the config
`exclude` list — no merge. Empty CLI keeps the config list intact.

Useful for:

- Auto-generated code (protobuf stubs).
- Vendor / third-party trees checked into the source tree.
- Integration test directories where mutation testing is too coarse.

Schema migrations are skipped without any config: Django
`migrations/0001_*.py` (in a package) and Alembic `versions/*.py` (next to
`env.py`) show up as `migrations` in the skip summary. Their survivors mean
"no test reads this column's `max_length`", not a logic gap, and on a Django
app they can be half the mutants. `--mutate-migrations` (or
`mutate_migrations = true`) mutates them anyway.

To skip a whole file, `--exclude` is the usual tool; a
`# fermut: ignore-start` with no matching `ignore-end` also runs to the
end of the file. Inline markers also come in region forms
(`ignore-start` / `ignore-end`, `ignore-block`), and the
`ignore_patterns` config key drops every line matching a regex. See
[inline ignore markers](../reference/operators/inline-ignore.md).

## `--coverage`

Per-test selection — narrow which tests run per mutant. See the
dedicated **[Coverage guide](coverage.md)**.

```sh
fermut coverage     # writes .coverage
fermut run src/     # finds it and keeps it fresh
```

fermut reads coverage.py's native `.coverage` SQLite database directly
and sniffs the file's format, so a legacy `coverage.json` export works
here too. Pass `--coverage <path>` for a file somewhere else; fermut uses it
as it is and never refreshes it (precedence: `--coverage` > config
`coverage = "…"` > auto-discovered `.coverage` > none).

## `--sample`

Random subset of mutants. Useful for local dev cycles when you
want to iterate fast and don't need full signal.

```sh
fermut run src/ --sample 0.25 --sample-seed 0
```

Deterministic per `--sample-seed`. The `local` profile uses
`sample = 0.25, sample_seed = 0`.

### Reading a sampled score

A sampled score is an estimate, so fermut prints a 95% confidence interval and
the sample size (the mutants that got a verdict) next to it:

```text
score: 60.7% (95% CI 50.0–70.5%, n=84)
```

Testing every mutant would most likely give a score inside that range. Two
sampled scores whose ranges overlap a lot may not differ at all: raise the
ratio before reading anything into the gap. The range narrows with the square
root of the sample size, so halving it takes about four times the mutants.

It is a [Wilson interval](https://en.wikipedia.org/wiki/Binomial_proportion_confidence_interval#Wilson_score_interval),
which stays usable for small samples and scores near 0% or 100%. It covers
sampling error only, not flaky tests or equivalent mutants, and is a little too
wide when the ratio is high. `--fail-under` compares the score itself, not the
range.

There is no interval when `--max-time` stopped the run early or `fermut merge`
pooled several projects: the tested mutants are then not a uniform sample. In
JSON it is [`summary.score_interval`](../reference/json.md).

## `--ruff-filter`

Skip mutants that introduce new ruff lints. Off by default.

```sh
fermut run src/ --ruff-filter
```

Lower-value than the ty filter — ruff lints are advisory, so
"introduces a lint" doesn't always mean "the mutant is broken".
Enable when you want maximum noise reduction.

## `--no-ty-filter`

Disables the ty pre-filter. **Do not turn this off unless you have
a specific reason** — it drops about 30–40% of covered mutants
before they cost a test run
([benchmarks](../reference/benchmarks.md#ty-filter)).

```sh
fermut run src/ --no-ty-filter
```

Off-switch for environments where `ty` isn't installable.

### Embedded vs subprocess ty (default: embedded)

fermut runs ty in-process by default, using the `ty_project` crate.
On a 9,762-mutant project this is ~13× faster than spawning a `ty`
subprocess per mutant (10.86s vs 141.72s cold, 4.97s vs 142.23s warm
on the same hardware). The first run after a fermut upgrade may take
longer while typeshed warms.

Force the legacy subprocess path for debugging:

```sh
FERMUT_TY_EMBEDDED=0 fermut run src/
```

Use this only when you suspect the embedded checker is misclassifying
a mutant. On a large application (29,792
mutants): embedded's reject set is a strict subset of subprocess's —
the only divergence is 156 mutants in `alembic/versions/` that the
subprocess path over-rejected because tempfile invocations couldn't
resolve project imports. Embedded surfaces strictly more
mutation-testing signal than the subprocess path; there is no known
case where embedded over-rejects.

### ty result cache

ty verdicts persist to `.fermut/ty-cache.json` so unchanged mutants
short-circuit on subsequent runs — that's where the warm-run number
above comes from. Cache key is
`(ty_version, ast_hash(file), mutant_range, replacement)`:

- AST hash invalidates on any structural source change.
- ty version invalidates on `ty` binary upgrade.
- Schema bumps drop the cache entirely.
- With [`FERMUT_CACHE_KEY`](../reference/environment-variables.md) set, a file
  that is unsigned or was changed by hand is ignored.

No flag — the cache is always on. Delete `.fermut/ty-cache.json` to
force a cold rerun.

## Inline ignore markers

Drop mutations on specific lines without changing flags:

```python
x = compute() + offset    # fermut: ignore
y = a if flag else b      # fermut: ignore[arith-op-swap, bool-op-swap]
return value or fallback  # fermut: ignore[bool-op-swap]
```

Use for known-equivalent mutants or boundary cases your tests
intentionally don't probe. Prefer this over `--skip-ops` when the
problem is one specific line, not a whole operator.

See the **[operators reference → inline ignore markers](../reference/operators/inline-ignore.md)**
for the full syntax.

## Composing filters in CI

The PR-gate sweet spot is the full stack:

```sh
fermut run src/ --tests tests/ \
    --diff-only origin/main \
    --coverage .coverage \
    --ops arith-op-swap,compare-op-swap,boundary-shift,ror-equality,ror-const,bool-op-swap,bool-operand-drop,bool-const,return-value-to-none \
    --timeout 15
```

This is what `fermut init --profile pr-gate` writes for you. The
`ops` list names both the `classic` operators and the `minimal`
profile's (`ror-*`, `bool-operand-drop`, `bool-const`), so an
ordering compare or an `and`/`or` condition keeps its full set under
either profile. When you write your own `ops`, include those too:
an allowlist with only `compare-op-swap`/`boundary-shift` leaves an
ordering compare just one `boundary-shift` mutant under `minimal`.

## Where next

- **[Operators](../reference/operators/index.md)** — every operator name +
  example.
- **[Coverage](coverage.md)** — the per-test context setup.
- **[Configuration](../concepts/configuration.md)** — file vs CLI
  precedence.
