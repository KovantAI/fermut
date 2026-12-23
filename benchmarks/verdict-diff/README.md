# Verdict-diff gate

The last release vs a candidate build on pinned real repos
(`../configs/repos.toml`): the same mutant must get the same verdict. Runs
weekly and on demand in `.github/workflows/verdict-diff.yml`. Run it by hand
before tagging a release.

```sh
python3 -m venv /tmp/base && /tmp/base/bin/pip install fermut==0.10.0
cargo build --release
python3 benchmarks/verdict-diff/verdict_diff.py \
  --base /tmp/base/bin/fermut --cand target/release/fermut \
  --repo markupsafe --repo pyjwt --work /tmp/vd --out /tmp/vd/diff.json
```

Each binary gets its own clone and venv, so neither sees the other's mirror,
cache or `.coverage` (a copied `.coverage` keeps the first clone's paths). The
candidate's venv is constrained to the base's `pip freeze`. Coverage is
recorded with plain pytest-cov, the same for both, under an empty coverage
config and `COVERAGE_CORE=ctrace` (per-test contexts on Python 3.14).

## What fails

- **Flip**: a mutant both runs generated (matched by root-relative id) whose
  verdict class differs. `killed` and `timed_out` are one class, detected, so
  a slow runner turning one into the other is not a flip. Exit 1.
- Mutants only one side generated are listed per operator but don't fail:
  operator changes add and drop mutants on purpose. Check the list when it
  isn't expected.

## Allowlist

`allowlist.txt`: `<repo> <mutant id>  # reason`, for a flip that is the point
of the release (a fixed false kill). Clear entries once that release is the
base.

Self-check: `python3 benchmarks/verdict-diff/test_verdict_diff.py`.
