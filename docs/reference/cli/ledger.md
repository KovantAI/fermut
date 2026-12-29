# `fermut ledger`

Mark mutants as **equivalent** (no test can tell them apart) or
**accepted** (a real gap you chose not to test) in `.fermut/ledger.toml`,
without touching the source. They show as `equivalent` with source
`ledger:<kind>` and leave the score: at once in every command that reads
the report (`show`, `next`, `explain`, `suggest`, `autofix`, `dashboard`,
`merge`, MCP), and in the history (`fermut score`, `trend`, gates) from the
next `fermut run`.
See [Equivalent mutants](../../guides/equivalent-mutants.md#without-touching-the-source-fermutledgertoml)
for the ledger format and how stale entries are reported.

```sh
fermut ledger add <SELECTOR>... --kind equivalent|accepted --reason <TEXT> [--author <NAME>]
```

| Flag              | Effect                                                                         |
|-------------------|--------------------------------------------------------------------------------|
| `<SELECTOR>...`   | Mutants from the report: 1-based index, id or key, or a unique substring (as in `fermut show`). Stored by key. |
| `--kind`          | `equivalent` or `accepted` (required).                                         |
| `--reason <TEXT>` | Why (required). Shown by `fermut show`.                                        |
| `--author <NAME>` | Who decided.                                                                   |
| `--report <PATH>` | Report to resolve selectors in. Default `.fermut/last.json`.                   |

Only survived or errored mutants can be added; a key already in the ledger
is refused. Entries are appended, so comments you wrote are kept.

Baseline every current survivor of a legacy codebase, then let the gate
catch new ones:

```sh
fermut show --status survived --format ids | tr '\n' '\0' \
  | xargs -0 fermut ledger add --kind accepted --reason "legacy baseline"
```

## `fermut ledger remove`

```sh
fermut ledger remove <KEY>...
```

Removes the entries with these keys (as `add` printed them, or as they
appear in the file). A key the ledger doesn't have is an error and nothing
changes. Other entries, and comments not directly above a removed entry,
are kept.

## `fermut ledger prune`

```sh
fermut ledger prune --stale [--report <PATH>]
```

Removes the entries the report proves stale, the ones `fermut run` warns
about: the mutant is now killed or timed out, or the key matches no mutant
of a file the report covered (the source was edited). An entry for a file
the report didn't cover is kept. `--report` defaults to
`.fermut/last.json`. Prints each removed key and why.

Neither command asks under the Claude Code guard hook: removing an entry
can only lower the score.

Commit `.fermut/ledger.toml` so the team shares it. `fermut clean` keeps it.
