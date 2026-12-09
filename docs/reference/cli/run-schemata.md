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
logged, and mutants they kill run the normal way.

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

The run logs how many mutants the schema served and how many ran normally.
Cached verdicts are shared with normal runs. The baseline check is always a
normal pytest run.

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
