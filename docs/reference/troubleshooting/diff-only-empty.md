# `--diff-only` finds nothing or fails

`--diff-only <base>` diffs the merge-base of `<base>` and `HEAD`
against the **working tree**, so both committed and uncommitted edits
count. An untracked file counts as changed throughout.

## The run fails with a git error

**Symptom.** `fermut run` stops before mutating, with either of these
errors:

```
git failed (…): fatal: …

hint: the diff base could not be resolved. Point `diff_only`/`--diff-only` at a branch or commit that exists locally (e.g. `origin/main`), fetch it first, or turn diff scoping off with `--no-diff-only`.
```

```
no merge-base between "main" and HEAD — unrelated histories. …
```

**Cause.** Almost always a shallow CI checkout (`fetch-depth: 1` on
`actions/checkout`): the base branch isn't fetched, or its history
doesn't reach the merge-base.

**Fix.** Set `fetch-depth: 0` in the checkout step:

```yaml
- uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1  # v7.0.1
  with:
    fetch-depth: 0
```

Alternatively, point `--diff-only` at a ref that exists locally, such
as `origin/main`.

## The run succeeds with zero mutants

- **You are on the base branch** (e.g. a nightly job on `main` with the
  `pr-gate` profile's `diff_only = "main"`). There is no diff, so no
  mutants are generated. For full sweeps, pass `--no-diff-only`.
- **The new file is gitignored.** Untracked files count as changed, but
  ignored ones don't. Remove the ignore rule or `git add -f` the file.
