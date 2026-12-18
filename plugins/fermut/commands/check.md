---
description: Mutation-test your uncommitted Python changes and report the survivors
argument-hint: [extra fermut run flags]
---

Run fermut on the lines changed since the last commit (new, untracked files
included):

```
fermut run --since HEAD --fail-under 0 $ARGUMENTS
```

Then report, in a few lines: the score over the changed lines, how many
mutants survived, and the survivors grouped by file (file:line, the
mutation, its key). If nothing changed or nothing was mutated, say so. Don't
write tests yet; offer to, or to hand a file to the `survivor-killer` agent.
