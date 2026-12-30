# Schemata

How [`fermut run`](run.md) runs mutants in forks of one pytest process
instead of a fresh pytest each. On by default with the pytest and rstest
runners on Unix; `--no-schemata` turns it off.

By default every mutant gets a fresh `pytest` process: start Python, import
pytest and your package, collect the selected tests, then run them. On most
suites that startup is most of each mutant's time. With the pytest runner on
Unix, fermut instead pays it once:

1. Before the first mutant, fermut builds one *schema*: a copy of the project
   in which every mutant inside a function body is compiled into its
   function behind a switch on the active-mutant number. Only mutants that
   can run are built in (`--sample`, coverage and the other cheap filters
   apply first).
2. One *template* — a pytest session that imported and collected the suite
   once — serves every worker. Until it is ready, workers run mutants the
   normal way instead of waiting.
3. For each mutant, the template forks a child with that mutant switched on.
   The child runs the same selected tests a spawned pytest would, in the same
   order, with `-x`, its own `tmp_path` root and the same timeout, and pytest's
   end-of-session checks (a leaked file under `filterwarnings = error` still
   fails it). Children run side by side.

Whole runs were 1.5–3.9× faster on most suites tested, and the template costs
one copy of your loaded suite in memory (88–728 MB on the suites tested).
Timeouts become the main cost, since forking can't make a hanging mutant
finish sooner. The default
[timeout budget](run.md#timeout-budgets) of `3 × baseline + 5 s` (on for
every run, schemata or not) keeps that cost bounded.

[`fermut hom`](hom.md#schemata) runs its higher-order mutant pairs on the
same template.

## What runs the normal way

A fork isn't a fresh process, so fermut only takes a verdict from it when the
fork can't have made a difference. Everything else runs the normal way, and
the verdict is the same either way:

- **mutants outside function bodies** (module level, class bodies,
  decorators, default arguments): the template already ran that code;
- **mutants in a function that already ran while the template imported and
  collected** (a registry filled at import, a decorator factory): whatever it
  built before the fork used the original code;
- **mutants whose source triggers a compile-time warning**, which
  `filterwarnings = error` would turn into an import error for the whole
  file;
- **a kill or timeout the same tests reproduce with no mutant active.** Every
  kill from the schema, and every timeout inside a test, is confirmed by
  re-running the tests that child ran, in the same order, in a fork with no
  mutant switched on. They can fail or hang there when collecting the whole
  suite left state behind that a cold run of a few tests never sees — a test
  module that changes a global at import, which only a test's teardown puts
  back. Confirmation is cached per list of tests, so it usually costs one
  short fork. A confirmed timeout stands without a normal re-run: the fork
  had already imported and collected, so a cold run given the same budget
  would run out of time too;
- **a timeout before any test began** (collection, a fixture, the helper):
  there is nothing to confirm it against;
- **a fork that crashes.** Some system libraries aren't safe to use in a
  forked child — on macOS, DNS lookups, Kerberos (psycopg2 connecting) and
  some native libraries crash it. (System proxy settings, which aiohttp,
  httpx and requests look up on every request, are read once before forking,
  so those work. On macOS fermut also starts the template with
  `OS_ACTIVITY_MODE=disable` and `PGGSSENCMODE=disable`, so unified logging
  and libpq's Kerberos encryption, which crash a fork, stay off; a value you
  export wins.)

Before serving mutants, fermut runs the suite on the schema with no mutant
active, split across the workers. Tests that fail, crash or hang there are
logged, and mutants they kill run the normal way. The log line names up to
ten of them and groups the failures by the first line of each error, most
common first:

```text
schemata: with no mutant active, 97 test(s) fail and 0 crash or hang in a forked run (…); mutants they kill run normally; failures: MemoryError (95), AssertionError: nope (2)
```

Many `MemoryError`s there usually mean the fork has too little memory left
under `--max-memory`, not a problem in your tests: see [Memory](#memory).

Two common reasons a test passes in a normal run but fails in a fork with no
mutant active:

- **it reads your source files as data** (`ast.parse`, hashing, generating
  code or docs from them). In the schema those files hold fermut's rewritten
  functions, not your source;
- **it snapshots global state at import** (`BASELINE = dict(REGISTRY)`) and
  compares against it later. The template imported every test module, so the
  snapshot already holds what the rest of the suite registered.

Neither changes a verdict: the mutants those tests kill run the normal way,
and only they lose the speed-up. Taking the snapshot in a fixture instead of at
import wins it back for the second kind. Don't skip such a test in a fork: a
test that can't run there can't kill a mutant there either.

Confirmation guards one direction; an **audit** spot-checks the other. About
5% of survivors and timeouts from the schema (picked by mutant id, so the same
ones every run, plus the first one) are re-run the normal way, and that run's
verdict is the one reported. If the normal run disagrees on detection — it
kills a mutant the fork let survive, or lets survive one the fork timed out —
fermut warns with its id; please report it. `--no-schemata` gives the normal-run verdict for
every mutant. The summary line counts how many were audited and how many
agreed.

Cached verdicts are shared with normal runs. The baseline check is always a
normal pytest run.

## The end-of-run summary { #summary }

At the end the run logs how many mutants the schema served, how many of those
timed out, and how many ran the normal way and why, most common reason first:

```text
schemata: 1520 mutants run from the schema (41 timed out), 307 run normally (kill or hang not confirmed 210, outside the schema 60, ran in the template 37)
```

| Reason | What it means |
|---|---|
| `outside the schema` | Outside a function body, or its source triggers a compile-time warning, so it isn't built into the schema. |
| `ran in the template` | Its function already ran while the template imported and collected. |
| `kill or hang not confirmed` | The same tests also fail or hang with no mutant active, or the tree changed under them. |
| `kill didn't reproduce` | Re-run with the mutant still active, the same tests passed or failed differently, so something else broke them: usually a test in another fork writing into the shared project tree. See [Tests running side by side](#side-by-side). |
| `while checking the suite` | Ran while the workers were still running the no-mutant check. |
| `suite check failed` | The no-mutant check itself broke, so nothing is served. |
| `no template` | The template wasn't ready yet, couldn't start, or stopped answering. See [When the template won't start or dies](#template-failures). |
| `no schema` | The schema couldn't be built. |
| `tree changed` | Tests changed the project tree and it couldn't be put back. See [Files tests leave behind](#files-left-behind). |
| `fork broke` | The forked child failed inside fermut's helper (exit 3 with a traceback). fermut warns once with the first traceback. |
| `fork crashed` | The forked child died of a crash signal, usually a library that isn't fork-safe. |
| `test id not collected` | A selected test id the template didn't collect (pytest exit 4). |
| `hung outside a test` | Timed out before any test began, so there is nothing to confirm it against. |
| `other exit code` | An exit code the schema doesn't score. |

Every one of these still gets a verdict from its normal run. A few
`outside the schema` and `kill or hang not confirmed` mutants are typical.
When most mutants run normally for one reason, that reason is where the speed
went.

## Files tests leave behind { #files-left-behind }

Forks share one copy of the project. A test that changes files inside the
project tree and doesn't put them back (it failed before its cleanup under a
mutant, or never cleans up) would change that copy for every later fork.
After each kill or timeout, fermut checks the copy. When it has changed,
fermut waits for running forks to finish, puts the files back, warns with up
to five of the paths, and keeps serving:

```text
--schemata: tests changed files inside the project tree and didn't put them back (src/pkg/out.json); fermut put them back, so forks keep running from the schema
```

The remaining mutants run the normal way (reason `tree changed`) when:

- a changed file is one of the schematized sources (`… holds the schema`);
- the copy has already been put back three times in this run
  (`put back 3 times already`), or putting it back failed;
- tests keep creating files that are gone again by the time fermut checks,
  so each check pauses every fork for nothing.

Verdicts don't change; only the speed-up is lost. To keep it, have the test
write under `tmp_path` instead of the project tree.

### Tests running side by side { #side-by-side }

The shared copy is shared *while tests run*, not just between mutants.
Without schemata each worker has its own copy and runs one mutant at a time,
so a file a test writes and deletes again is never seen by another test.
Under schemata, a test in one fork that briefly writes a file into the
project tree can break a test in another fork that reads the tree at that
moment: a `shutil.copytree` of the project fails with `shutil.Error` when a
file vanishes between listing and copying.

fermut can't vouch for such a kill by re-running the tests with no mutant
active: they pass there, which looks like the mutant's doing. So once
anything has been created, changed or deleted in the shared copy, even if it
is gone again (its directory's modification time tells), every kill
from a fork also has to happen again, failing the same tests, when those
tests re-run in the same order with the mutant still active. One that
doesn't runs the normal way (reason `kill didn't reproduce`), and fermut
warns once with the test, its error and what the re-run did:

```text
--schemata: tests/test_export.py::test_copy failed with a mutant active; failures: shutil.Error: [...] (1), and re-run with it the same tests passed; such kills run normally. Forks share one copy of the project: a test that writes files into it, even briefly, can break tests running at the same time in other forks (use tmp_path for files tests write)
```

A suite that never writes into its tree skips the re-run. For the others it is
one extra fork per kill, usually a single test under `-x`. fermut looks only
at the project tree: two forks that clash over something outside it, such as a
fixed path in `/tmp` or a port, can still make a false kill, as two workers
can with `--no-schemata`. On a test fixture built to clash
(one test writing and deleting files in the tree, 40 tests copying it), it
took schemata runs from 1–3 false kills each to none in three runs, against
`--no-schemata`. When clashes are that frequent the re-run can clash too and
send a real kill the normal way: the verdict stays right, the run gets
slower. Kills that clash the same way twice would still count, so the fix
belongs in the suite: have tests write under `tmp_path`, and copy only the
paths a test needs rather than the whole tree. `--keep-output` records each
killing test's output in the report, which shows what broke it.

## Memory { #memory }

The template holds your whole imported suite, and every fork starts as a copy
of it. On Linux the [`--max-memory`](run.md#memory-cap) cap counts that
inherited memory, so a mutant's tests get only what is left under the cap.
fermut logs the split when the template starts:

```text
schemata: the template holds 2200 MiB, which each fork's --max-memory cap of 3072 MiB counts; 872 MiB left per mutant
```

Under 1 GiB left, this is a warning: tests that allocate can fail with
`MemoryError` in a fork where a normal run passes, and the mutants they kill
run normally. Raise `--max-memory`. With the default cap, which is sized from
the baseline, this is rare. fermut measures and logs this on Linux only.

## When the template won't start or dies { #template-failures }

If the template can't start, every mutant runs the normal way and fermut warns
once with the reason and the tail of the template's stderr. That tail usually
holds the actual problem: the usage error or conftest import failure that
stopped pytest, for example `template refused: pytest exited 4 before the test
loop`. Run the same pytest command yourself to see it in full. A template that
never became ready gets the same stderr tail.

If the template dies during the run, the remaining mutants run normally and
the warning includes its exit status and stderr tail. Killed by `SIGKILL`
with no traceback usually means the OS ran out of memory: lower `--jobs` or
set a smaller `--max-memory` so runaway mutants stop sooner.

Either way the run's verdicts are still right, only slower. `--schemata`
(required) doesn't make these an error; it only refuses a setup that can't
fork at all.

## Django

With pytest-django, the test database is normally created on the first test
that needs it — in every fork, so each mutant pays for creating it and running
every migration (healthchecks: 1.0 s of a fork's 1.5 s). When every database's
test DB is **in-memory SQLite** (the default for an SQLite `DATABASES` entry
without `TEST.NAME`), the template creates and migrates it once before forking,
and each fork gets its own copy: rows one mutant's tests write never reach
another's. healthchecks `hc/api/decorators.py`: 225 s → 81 s, same verdicts.
Mutants in code the migrations run (a `RunPython` helper, a `post_migrate`
handler) run the normal way, like any code that ran in the template.

Any other test DB — Postgres, MySQL, SQLite with `TEST.NAME` — is still created
per fork, and per worker in a normal run, each under its own name (see
`TOX_PARALLEL_ENV` in [environment variables](../environment-variables.md)).
So is the DB when a conftest overrides `django_db_setup`. If creating the test
DB fails in the template, fermut runs every mutant the normal way, where the
same failure shows up as a red baseline. `--nomigrations` (via `--pytest-arg`)
makes the per-fork build cheap at the cost of testing against models instead of
migrations; `--reuse-db` has no effect on an in-memory DB.

## Turning it off, and where it doesn't apply

`--no-schemata` / `schemata = false` turn it off. `--schemata` /
`schemata = true` require it, so an unsupported setup is an error instead of a
silent normal run. It needs:

- the **pytest runner** or **rstest** (on by default with both). Under
  rstest the template runs the suite on rstest's own vendored pytest, as
  rstest does, on the `python` beside the `rstest` binary. Or **unittest** when asked for (`--runner
  unittest --schemata`; off by default there). The template runs
  `unittest discover` once, and each fork runs the whole suite, stopping at
  the first failure, as `python -m unittest discover -f` does. unittest
  never narrows to covering tests, so a survivor still runs every test: the
  fork saves the interpreter start, imports and discovery only. That's why
  it stays off by default: on every open-source unittest suite measured
  (markdown, simplejson, idna, more-itertools, tomli, tornado, Biopython),
  those take 0.3 s or less, and runs with and without schemata take the same
  time. Turn it on if your test modules import something heavy at load time;
  verdicts match either way;
- **Unix** (it forks; on Windows every mutant runs the normal way);
- a project interpreter of **Python 3.10 or newer**. Use `--python` /
  `python` when pytest runs under an interpreter other than the one behind
  `pytest` on `PATH`.

One thing behaves differently in a fork, by nature: test parameters computed
during collection (`datetime.now()`) are as old as the template. Hash order
doesn't: fermut pins `PYTHONHASHSEED` for the template and every normal run
alike (your own exported value wins), so set and dict iteration order is the
same in a fork, a normal run, and the next run. Each fork also gets its own private `HOME`
(see `--no-private-home`), removed when it exits, as each worker does in a
normal run.
