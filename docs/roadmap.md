# Roadmap

What's next, what comes later, and what recently shipped. No dates: pre-1.0
ordering depends on demand and contributor bandwidth. Live work is tracked at
<https://github.com/KovantAI/fermut/issues>.

## Next

The two tracks with the highest return today.

**Distribution: less setup.** Runs are quick now, so setup friction is what
holds adoption back.

- **Docker image.** Pinned version, with ty, ruff and coverage preinstalled.
- **VS Code plugin.** Inline survivor decorations, "run mutation on this
  file", hover to see the mutant.
- **Pre-commit hook.** A packaged `.pre-commit-hooks.yaml`; today's
  pre-commit guide is local-only.
- **Homebrew formula.** `brew install fermut`.

**Higher-order mutants.** Combine two operators on the same source to catch
tests that pass under any single mutation but fail under interactions. The
experimental [`fermut hom`](reference/cli/hom.md) measures them; mutating
with them in `fermut run` is open.

## Later

**Engine**

- **Incremental mode.** A daemon that watches the source tree and re-evaluates
  only the affected mutants, the sibling of `--watch`.
- **Sharper test ordering.** Predict the killer from per-line hit weight or
  call-graph proximity when there is no history. This would also improve which
  mutants `--max-time` tests first.
- **Built-in remote cache** (`--remote-cache URL`), pending demand. Sharing
  through CI caches or an object store [works today](guides/shared-cache.md).
- **Shared ty base across workers.** Each worker loads typeshed once. Low
  priority, and it needs cheap database forking in ty's API.

**Operators for modern Python**

- `asyncio.gather` argument reorder.
- `match`/`case`: pattern swap, wildcard insertion, case reorder.
- Exception chaining: a `from None` ↔ `from e` swap.
- Type annotations: `List[T]` → `Iterable[T]`.

**Reports**

- Filter the HTML report by operator and status.
- A resource report: wall-clock, memory and pytest invocations per filter
  stage and operator.

## Shipped

The [changelog](https://github.com/KovantAI/fermut/blob/main/CHANGELOG.md) has
every release. The larger items that used to be on this page:

- [GitHub Action](guides/github-action.md) and
  [`pytest --fermut`](guides/pytest-plugin.md)
- [Cache sharing](guides/shared-cache.md) across machines and CI runners
- [Time-boxed runs](reference/cli/run.md#time-boxed-runs-max-time) and
  [smart test ordering](reference/cli/run.md#smart-test-ordering)
- The in-process [`ty` filter](guides/filters.md)
- Async, `match` guard, exception-chaining and type-annotation
  [operators](reference/operators/index.md)
- Prebuilt wheels on [PyPI](reference/policies/distribution.md)

## Want to push something up the list?

Open an issue with the use case. Items move based on:

1. **Concrete blocker:** someone can't ship without it.
2. **High leverage:** small change, large multiplier.
3. **Contributor bandwidth:** items with a paired PR move first.

To contribute, start with **[Internals](reference/internals/index.md)** and
**[Adding an operator](reference/internals/adding-operators.md)**.
