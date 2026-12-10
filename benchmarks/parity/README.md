# fermut ↔ mutmut detection-parity harness

Measures whether switching from mutmut to fermut loses detection, across repos
that already have a completed mutmut 3.x run under `../fixtures/mutmut-<repo>/`
and a fermut worktree + coverage under `../fixtures/fermut-<repo>/`.

Published results + interpretation: `docs/reference/parity.md`.

## Scripts

| script | purpose |
|---|---|
| `extract_mutmut.py` | Pull per-mutant `{status, file, before/after line}` from a finished mutmut run. Status from `mutants/**/*.py.meta` `exit_code_by_key` (0=survived, 1=killed, 33=no-test→dropped); diffs via `mutmut show`. Fans out, caches to JSON. |
| `compare.py` | Detection comparison. Matches on **source position** (see below); pass the mutmut worktree as the 4th arg. Reports exact-mutation overlap, both-killed/both-survived, and **detection-loss** (mutmut killed / fermut survived). |
| `map_operators.py` | Operator-catalogue gap. Classifies each mutmut mutation by kind, reports how many fermut covers (exact / same-line / none = true hole). |
| `parity_all.py` | Cross-repo driver: generate fermut, extract mutmut, aggregate catalogue holes + detection-loss per repo. Needs Python ≥3.11 (`tomllib`). |

## Key design points

- **Match on source position.** `mutmut show` diffs the function alone, so its
  hunk line is an offset from the function's first line (leading comments,
  else first decorator, else `def`). `compare.mutmut_line` adds it to the
  function's start in the mutmut worktree (the id `x_<fn>` / `xǁ<Cls>ǁ<meth>`
  names it) and checks the text matches. Unplaceable mutants fall back to
  line-text matching, counted apart (`detection_loss_text_match`, `unpinned`).
- **Catalogue (generation) vs detection (execution).** The catalogue gap uses
  *all* fermut mutants including coverage-`skipped` (they were still generated) —
  `load_fermut(..., include_skipped=True)`. Detection-loss uses only executed
  mutants. Conflating the two over-counts the gap ~4× (a coverage-filtered line
  is not a catalogue hole).
- **Repo-relative paths.** `load_fermut(root=<fermut-worktree>)` makes fermut's
  absolute paths repo-relative so any package layout aligns with mutmut's
  relative diff paths.

## Quick run (one repo, catalogue view)

```sh
VENVS=../fixtures/.venvs
FERMUT=../../target/debug/fermut

python extract_mutmut.py ../fixtures/mutmut-pyjwt "$VENVS/mutmut-pyjwt/bin" mutmut-pyjwt.json

( cd ../fixtures/fermut-pyjwt &&
  PATH="$VENVS/fermut-pyjwt/bin:$PATH" "$FERMUT" run jwt --tests tests \
    --coverage "$PWD/coverage.json" --parity --sample 0.003 \
    --no-verify-baseline --no-history --no-cache --json ../../parity/gen-pyjwt.json -q )

python compare.py gen-pyjwt.json mutmut-pyjwt.json report-pyjwt.md
python map_operators.py gen-pyjwt.json mutmut-pyjwt.json operators-pyjwt.md
```

A tiny `--sample` is enough for the **catalogue** view: every generated mutant
(sampled-out ones as `skipped`) is still written to the JSON, so the full
generation set is captured without paying for full execution. For
**detection-loss** you need a full (unsampled) `fermut run` so verdicts exist.

## Notes / gotchas

- Use the current `target/debug/fermut` (or a fresh release build) — fixture
  venvs may hold an older wheel without `--parity` / current operators.
- click / starlette: mutmut 3.x can't cleanly instrument them; excluded.
- `parity_all.py` rebuilds each fixture's coverage with `fermut coverage
  --full`: an old fixture DB can be incomplete yet look current. Don't run
  `fermut run` on a single file in a fixture with its auto-discovered
  `.coverage`: the in-run refresh measures that file alone and drops most
  contexts.
- `parity_all.json` (the per-repo summary) is committed; the per-repo
  `fermut-*.json` / `mutmut-*.json` inputs are regenerable and ignored.
- more-itertools: full execution is slow (infinite-iterator mutants hit the
  per-mutant timeout). The catalogue view via sampled generation is fast and
  sufficient for the operator-gap measure.
