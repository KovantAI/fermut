# `fermut subsume`

Find the **dominator mutants** in a recorded run: the few mutants whose kills
guarantee every other kill. Prints how many mutants that saves and the
**dominator score**, and writes the class map to `.fermut/dominators.json`.
Runs no tests.

```sh
fermut run src/pkg --no-cache --record-kill-sets kill-sets.jsonl
fermut subsume kill-sets.jsonl
```

| Flag                  | Effect                                                                     |
|-----------------------|----------------------------------------------------------------------------|
| `<KILL_SETS>`         | JSONL from `fermut run --record-kill-sets` (required).                      |
| `-o, --output <PATH>` | Where to write the store. Default `<project root>/.fermut/dominators.json`. |
| `--format human\|json` | Summary on stdout. `json` prints the `stats` object below.                 |
| `--tests`             | Print the [per-test report](#per-test-report-tests) instead. Writes no store. |
| `--coverage <PATH>`   | With `--tests`: `.coverage` DB, to list tests that kill nothing and keep every covered line in the cover. |

`--record-kill-sets` is experimental. It drops pytest's `-x`, so every
selected test runs on a killed mutant (about 3.8× a normal run on pyjwt: 236 s vs 62 s).
Pass `--no-cache`: a cache hit runs nothing and records no kill-set.

## What it's for

Most killed mutants are redundant. On one line, `>=` → `>`, `18` → `19` and
`18` → `17` are all killed by the same boundary test; once you know that
test kills one of them, running the others tells you nothing new. A normal
run can't see this: it stops each mutant at its first failing test (`-x`)
and keeps only the verdict.

A **kill-set** keeps the rest: for each mutant, *every* covering test that
fails on it. `fermut run --record-kill-sets` writes one JSONL line per
mutant. With kill-sets you can compare mutants by what kills them:

![Kill-sets and subsumption: a grid of six mutants by four tests. m1 is killed by t1; m2 by t1 and t2; m3 by t1, t2 and t3; m4 and m5 by t4; m6 by nothing. m1 subsumes m2 and m3; m4 and m5 form one class; m1 and the m4/m5 class are the dominators.](../../assets/kill-sets-subsumption.svg)

What that buys:

- **A score that's harder to inflate.** The [dominator score](#dominator-score)
  counts each independent fault once, so a test that kills twenty
  look-alike mutants on one line counts once, not twenty times.
- **Faster full sweeps.** [`--only-dominators`](#fermut-run-only-dominators-experimental)
  runs the dominators and infers the rest (pyjwt: 62 s → 44 s, same
  verdicts).
- **Input for [`hom`](hom.md)**, which pairs mutants by shared killing
  tests.

Kill-sets describe the suite as it was recorded. Re-record after the tests
change. The recording run writes the test files' hashes to
`<kill-sets>.tests.json`; `subsume` warns when a recorded test file has since
been edited or deleted. Keep the two files together (CI artifacts included):
without the hashes there is no warning.

## What it computes

A mutant's **kill-set** `K(m)` is the set of tests that fail on it.

- `a` **subsumes** `b` when `K(a) ⊆ K(b)`. Every test that kills `a` also
  kills `b`.
- Mutants with the same `K` form one **class**. No recorded test tells them
  apart.
- **Dominators** are the classes no other class strictly subsumes. Kill all
  dominators and you have killed every killed mutant.

```text
kill-sets: 348 mutants (284 killed, 62 survived)
  left out: 0 killed without a kill-set, 2 timed out/errored
classes:   127 distinct kill-sets
dominators: 38 (86.6% fewer mutants to certify the 284 killed)
dominator score: 38.0% (38 dominators / 38 dominators + 62 survivors)
```

(pyjwt `jwt/api_jws.py`.)

The relations hold for the recorded suite, not for all possible tests
([Kurtz et al., 2014](../papers.md#subsumption-and-dominator-score)). Re-record after
tests change.

### Dominator score

`D / (D + S)`: `D` killed dominator classes, `S` survivors. Based on
[Ammann et al. (2014) and Kurtz et al. (2016)](../papers.md#subsumption-and-dominator-score).
The plain score counts every redundant, easily killed mutant. The
dominator score counts each independent fault once, so it is lower and harder
to inflate. Survivors have no kill-set to compare, so each counts as its own
class, which can only lower the score.

### What is left out

- **Timeouts and errors.** No kill-set was recorded.
- **Kills with an empty kill-set.** A mutant that breaks the module import
  fails collection before pytest names any test. An empty set would be a
  subset of every class and become the only dominator, so these are counted
  apart.

## Per-test report (`--tests`)

Which tests pull their weight against mutants:

```sh
fermut subsume kill-sets.jsonl --tests --coverage .coverage
```

```text
kill-sets: 9 mutants (6 killed, 2 survived, 0 errored, 1 timed out)
tests: 5 (2 sole killers, 2 redundant, 1 no kills)
droppable: 1 tests can go together without losing a recorded kill or covered line
  redundant  tests/test_calc.py::test_add_again (2 kills, all shared)
unproven: 1 more tests look droppable, but this recording can't tell; keep them
  no kill of its own: a weak test, or one checking what no mutant changes:
    no kills   tests/test_calc.py::test_label_smoke
covered line = a line in this .coverage: code it doesn't measure isn't guarded
droppable for mutation only: re-run with the tests deselected before deleting
```

- **sole killer**: kills at least one mutant no other test kills.
- **redundant**: kills, but every mutant it kills another test also kills.
  Judged one test at a time: two tests redundant with each other can't
  both go.
- **no kills**: covers a file the recording scored, yet fails on no
  mutant. Kill-sets list only failing tests, so this needs `--coverage`.

Because verdicts are one test at a time, the report also computes a
**cover**: a small set of tests that still kills every attributed mutant.
Tests outside it can go *together*, unless they are [unproven](#unproven-tests). If m1 is killed by `{a, b}` and m2
by `{b, c}`, all three are redundant, but the cover keeps only `b`. It is a
greedy set cover over the dominator kill-sets (covering a dominator covers
every mutant it subsumes): close to the smallest, not guaranteed minimal, and
blind to test run time.

Kills alone can drop coverage: a test may be the only one running a line
whose mutants all survived, or a line no operator mutates. With
`--coverage`, every line in `.coverage` that some test runs joins the
cover, so the tests outside it go without losing a kill *or* a line. That
includes files with no recorded mutant, such as those under
`[tool.fermut] exclude`; a test that runs only such files is not reported at
all, so it is never listed as removable. Code outside the measured source
(`--source`) is not in `.coverage` and is not guarded, and neither is a line
that runs only on some runs, such as a timing race. Under
branch coverage (`--cov-branch`) every branch arc joins it too, so a test
that is the only one taking a branch stays even when others run its lines.
Lines only import time runs are left out: no test owns them. Without
`--coverage` the cover guards kills only. Mutant paths and `.coverage` paths
match whether either is absolute or relative; if no recorded file matches,
fermut warns that it can't list tests that kill nothing.

### Unproven tests

A test outside the cover is **droppable** only if the recording says something
about it. Otherwise it is listed as **unproven** and kept, for one of these
reasons (JSON `unproven` value in brackets):

- **It never ran** (`not-run`): `.coverage` has its setup or teardown but no
  run phase, because it was skipped or its setup failed. It also doesn't count
  as covering for other tests. A test that skips inside its own body still has
  a run phase, so it isn't caught here.
- **It has no kill of its own** (`no-own-kills`): it kills nothing, or only
  mutants that more than half the suite kills (in suites of 20 tests or more).
  It may be weak, or it may check what no mutant changes, such as docs or a
  file in another language.
- **It runs a line whose mutant errored or timed out** (`unresolved-mutants`):
  that mutant has no kill-set, and this test may be the only one to catch it.
  Needs `--coverage`.

An errored mutant on a line that more than half the suite runs holds no test
back, or it would hold back all of them; fermut warns with the count. That
mostly happens when the test runner itself is in the measured source: record
`.coverage` with a different runner.

Lines a test runs in a child process are credited to no test, so the cover
can't keep one for them. fermut warns with the count of such lines inside
functions; `fermut coverage --full --subprocess` credits them. Lines run only
while importing count too, and stay uncredited.

When more than half the records errored, fermut also warns that the verdicts
rest on the few kills left. Fix the errors and re-record.

Parametrized cases outside the cover are grouped under their test function
(`tests/t.py::test_parse: 3/7 cases can go`, counted over the cases the
report saw). Delete a function's cases in one pass: pytest's generated ids
(`argname` + index, e.g. `kind2`) renumber once an earlier case is gone, so
the list stops matching after the first edit.

`--format json` prints one object per test: `test`, `kills`, `sole_kills`,
`verdict` (`sole-killer`, `redundant`, `no-kills`), `keep` (false when
droppable) and, for a test kept only for lack of evidence, `unproven`.
Weakest first.

Before deleting, confirm: re-run `fermut run` with the dropped tests
deselected and check the killed count holds.

This means redundant *for mutation*, not safe to delete. A test may check
what no operator mutates (I/O, logging, side effects). Record the full
scope with `--no-cache`: a sampled or partly cached recording misses kills.

## `dominator_score` in `fermut run`

When `.fermut/dominators.json` exists, `fermut run` adds `dominator_score` to
the JSON `summary`, but only if the store still describes the run:

- every scored mutant's file has the AST hash it had when `subsume` ran
  (comments and formatting don't count), and
- every killed mutant has a class in the store (timeouts without one are
  skipped, as `subsume` skips them).

Otherwise the field is left out. `-v` logs the reason. The score uses the
current run's verdicts: dominator classes with a member killed this run,
against this run's survivors. Survivors that another survivor at the same
compare or `and`/`or` subsumes are folded first, so each counts once (see
[Operator profiles](../operators/profiles.md#folded-survivors)).

The check is per file. Mutant ids include byte offsets, so an edit above a
function already renames its mutants, and a per-function check would not
save their classes.

## `fermut run --only-dominators` (experimental)

For full nightly sweeps. Instead of running every mutant, `run` uses the
store to skip mutants whose kill it can prove:

1. **Run first:** each dominator class's representative, plus every mutant
   the store can't vouch for: one whose file changed since `subsume`, one
   not in the store, and one that wasn't killed when recorded (a survivor,
   timeout or error).
2. **Infer:** a remaining mutant `m` counts as killed, without running, when
   a dominator of its class was killed this run by a test `t`, and `t` is in
   `m`'s recorded kill-set. `m` is unchanged and `t` failed on it when
   recorded, so `t` fails on it again. This is the same bet the killer-keyed
   cache makes.
3. **Run the rest:** mutants with no such kill.
4. **Audit:** re-run a sample of inferred kills (`--audit-inferred <RATE>`,
   default 0.05, at least one) against their test alone. If one doesn't die,
   its real outcome replaces the inferred one and `run` exits non-zero: the
   store is stale.

The filter chain still applies, so a mutant the chain would skip is skipped,
never inferred.

Inferred kills count in `killed` and the score. The summary also carries
`inferred_killed` and `observed_score` (the score with inferred kills removed
from both sides), and the human summary prints both. The HTML report marks
each inferred kill.

**What it can't see:** a test edited so it still fails on the dominator but
no longer on `m`. A test that stopped failing altogether can't cause a false
kill, because it must kill the dominator in this run. The partial case is
wrong until you re-record, and the audit samples for it. Re-record on a
schedule (e.g. weekly), and after test refactors.

Measured on pyjwt (6,555 mutants, coverage selection, no cache): the
recording run took 236 s, a normal run 62 s, and `--only-dominators` 44 s.
1,381 of 1,521 kills were inferred, and every verdict matched the normal run.
Auditing all 1,381 inferred kills found no failures. Most of the remaining
time goes to the 360 survivors, which always run.

Refused with `--diff-only` / `--since` (also when set in config) and with
`--record-kill-sets`. A diff-scoped run is the PR gate, and it scores observed
verdicts only. The flag also changes `config_hash`, so `trend` shows a config
change rather than a score move.

## `dominators.json`

```json
{
  "version": 2,
  "generated_at": "2026-10-06T19:37:29Z",
  "kill_sets": "kill-sets.jsonl",
  "stats": {
    "records": 348, "killed": 284, "survived": 62,
    "killed_unattributed": 0, "other": 2,
    "classes": 127, "dominators": 38,
    "reduction_pct": 86.6, "dominator_score": 38.0
  },
  "classes": [
    { "rep": "<mutant id>", "members": ["<mutant id>", "..."],
      "kill_set_size": 1, "kill_set": ["tests/test_x.py::test_y"],
      "dominator": true }
  ],
  "file_hashes": { "/abs/path/jwt/api_jws.py": "<ast hash>" }
}
```

`rep` is the smallest member id. Dominator classes come first.
