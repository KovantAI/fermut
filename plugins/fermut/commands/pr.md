---
description: Mutation-test this branch's changes against the base branch before opening a PR
argument-hint: [base branch, default main]
---

Base branch: `$ARGUMENTS` (if that's empty, use `main`).

Mutation-test the lines this branch changes relative to the base,
uncommitted and untracked files included:

```
fermut run --diff-only <base> --fail-under 0
```

Report the score over the changed lines and the survivors by file. For each
file with survivors, say whether they look worth a test or equivalent. If
the project's `fail_under` gate would fail, say so plainly: CI will fail the
same way. Offer to kill the survivors (the `survivor-killer` agent, one per
file) before the PR is opened.
