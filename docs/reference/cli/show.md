# `fermut show`

Inspect mutants from a prior JSON report. `fermut results` is an alias
(after `mutmut results`).

```sh
fermut show [REPORT] [SELECTOR] [--all | --status S]... [--file GLOB] [--op NAME]... [--format F]
fermut show [REPORT] SELECTOR --apply
```

| Argument / flag       | Effect                                                                  |
|-----------------------|-------------------------------------------------------------------------|
| `REPORT`              | Path to a JSON report from `fermut run`. Defaults to `.fermut/last.json`, which every `run` writes. |
| `SELECTOR`            | 1-based outcome index, the full mutant id or key, a key relative to the project root, or any substring of the id, key or printed `file:line@offset …` row. A partial selector matching more than one mutant (e.g. two operators at one offset) errors and lists candidates — pass the full id or the index to disambiguate. Omit for the summary list. |
| `--all`               | List every outcome, whatever its status.                                |
| `--status S`          | List only this status: `survived`, `killed`, `timeout` (or `timed_out`), `error`, `skipped`, `equivalent`, or `uncovered` (skipped because no test covers it). Repeatable. Without it (and without `--all`) the list holds every mutant a test could still kill: survived, timeout, error, uncovered. |
| `--file GLOB`         | List only mutants in files matching the glob, relative to the project root (`src/pkg/**`) or absolute. |
| `--op NAME`           | List only this operator, as the detail view's `operator :` line names it. Repeatable. |
| `--format F`          | List format: `text` (default), `json` (the selected outcomes, in the report's schema), `ids` (one key per line), or `tsv` (header row, then `index status key file line operator original replacement`; tabs, newlines and backslashes escaped). Only `text` takes a `SELECTOR`. |
| `--apply`             | Write the selected mutant into the working tree (`mutmut apply`) and print its diff. Refuses, changing nothing, if the file no longer holds the mutant's original text at its byte range (edited since the run: re-run first). Undo with `git checkout -- <file>`. |

Scripting: re-run every erroring mutant in one package —

```sh
fermut run $(fermut show --status error --file 'src/pkg/**' --format ids | sed 's/^/--mutant=/')
```

Detail view prints (in order): `file:line`, `operator : <name>`,
`status : <label>`, `id : <mutant-id>`, `key : <key>` (relative to the project root; stays valid across edits elsewhere in the file), `mutation : `<original>` → `<replacement>``,
then a blank line and a unified diff against the working copy.
Skipped outcomes append a `filter : <name>` line; errored outcomes
append `error : <message>`; equivalent outcomes append
`detector : <source>` + `reason : <reason>`. Diffs are regenerated on
demand from the mutant range + current source — keep in mind if the
file has changed since the run.
