# `fermut cache`

Inspect and trim the result cache (`.fermut/cache.json`) without running
tests. Each answer is decided the way a run decides it, so pass the same
run flags (`--tests`, `--timeout`, `--coverage`, `--python`, ...) as the
`fermut run` whose cache it is; a different flag reads as "run shape
changed". See [Caching](../../concepts/caching.md) for what the key holds.

```sh
fermut cache stats [PATH] [RUN FLAGS] [--format human|json]
fermut cache why <SELECTOR> [PATH] [RUN FLAGS] [--format human|json]
fermut cache prune [PATH] [RUN FLAGS] [--dry-run]
```

| Subcommand | Effect |
|------------|--------|
| `stats`    | Cache size, entries by status, orphan count, and how the next run would serve each mutant: `hit`, `killer_hit`, `survivor_delta`, `miss` (with a count per cause) or `filtered`. |
| `why`      | One line per matching mutant: its lookup, the stored entry's status, and the cause. `<SELECTOR>` is a key, id, glob or substring, as in `run --mutant`. |
| `prune`    | Drop orphan entries: keys no current mutant has because their file was deleted, or the file no longer yields that mutant. Entries for files this run doesn't mutate (other packages, `exclude`d) are kept. `--dry-run` only lists them. |

Miss causes:

| Cause               | Meaning |
|---------------------|---------|
| `no_entry`          | Never run under this key, or its code moved or changed shape. |
| `source_changed`    | The code the verdict depends on was edited (file, enclosing scope, or the code its tests run, per `cache_scope`). |
| `run_shape_changed` | Runner, interpreter, timeout, pytest args, coverage on/off, ... differ. |
| `tests_changed`     | Covering tests changed and the survivor can't be re-checked against only those. |
| `most_tests_changed` | More than half the covering tests changed, so the survivor runs fully instead of re-checking them. |
| `killer_changed`    | The test that killed it changed or no longer covers it. |
| `scope_changed`     | Covering tests or the run shape changed (no finer record kept). |
| `no_hash`           | The file couldn't be hashed. |

```console
$ fermut cache why boundary-shift
pkg/__init__.py::lt@27:boundary-shift:<-><=
  survivor_delta (cached survived): re-runs 1 of 2 covering tests: tests/test_m.py::test_lt
```
