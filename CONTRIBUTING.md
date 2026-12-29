# Contributing to fermut

Thanks for considering a contribution. This doc covers what you need to be
productive: dev setup, layout, workflow, and the rules-of-thumb the existing
code follows.

## Quick start

```sh
git clone https://github.com/KovantAI/fermut
cd fermut

# Rust toolchain (stable; MSRV is 1.83).
rustup default stable

# Build + run the test suite.
cargo test --all-features

# Optional: install pre-commit hooks so each commit runs fmt/clippy/check.
pipx install pre-commit
pre-commit install
pre-commit run --all-files   # the whole tree, once
```

The hooks are in `.pre-commit-config.yaml`. Tests are left out on purpose:
they run in CI.

Looking for something to start on? Try the issues labelled
[good first issue](https://github.com/KovantAI/fermut/labels/good%20first%20issue).
[Governance](docs/reference/policies/governance.md) says who decides what
gets merged.

The bundled sample lives in `examples/sample/`. Smoke-test mutation generation:

```sh
cargo run -- list examples/sample/src
# 39 mutants across the bundled calculator.py
```

## Required toolchain

| Tool | Version | Why |
|------|---------|-----|
| Rust | **1.83+** (MSRV declared in `Cargo.toml`) | Build the crate. CI's `msrv` job enforces this ([policy](docs/reference/policies/msrv.md)). |
| Python | 3.10+ | Target language; the bundled sample's tests need it. |
| `pytest`, `rstest` *or* stdlib `unittest` | latest | Only required when you actually run mutants. All three runners are supported. |
| `ty` | latest | Optional: the ty filter (on by default) runs in-process. The binary is only needed with `FERMUT_TY_EMBEDDED=0` or when the embedded checker can't be built. |
| `ruff` | latest | Only required when running with `--ruff-filter`. |

## Repository layout

```
src/
├── main.rs            crate entry
├── lib.rs             module map (see `//!` docs)
├── cli/               clap parser + dispatch + subcommand handlers + --watch mode
├── config/            runtime Config + TOML schema + walk-up loader
├── mutator/           AST visitor + operator catalog
├── emit.rs            byte-range source splice
├── coverage/          per-test coverage: which tests ran each line
├── filter/            Filter trait + one file per filter
├── runner/            Runner trait + pytest (also drives rstest) + unittest
├── engine.rs          parallel orchestration
├── cache.rs           per-mutant result cache
├── outcome.rs         one mutant's verdict + counts and scores
├── report/            Report + writers + GHA annotations
└── util/              small shared helpers
```

The full module list is in
[Internals → Crate map](docs/reference/internals/index.md#crate-map).

Every `mod.rs` opens with `//!` documenting what lives where. Start there
when navigating an unfamiliar area.

`tests/architecture.rs` lists the modules in layers and fails when one imports
a module from a higher layer. Move the shared code down rather than adding an
exception.

Limits, not counting comments and blank lines: 800 lines per file, tests
excluded (same test file), and 150 per function (clippy).

## Workflow

1. **Branch** off `main`. Use a descriptive name (`add-keyword-arg-drop`,
   `fix-cache-hash-collision`).
2. **Make your change**. Keep it focused — one PR, one concern.
3. **Run `cargo test --all-features` locally**. Add tests alongside the code
   you change. Under ~500 lines of tests, keep them inline in
   `#[cfg(test)] mod tests {}` at the bottom of the file (see e.g.
   `src/mutator/operators.rs`). Above that, use `#[cfg(test)] mod tests;`
   and a sibling `tests.rs` (`src/engine.rs` → `src/engine/tests.rs`,
   `src/runner/mod.rs` → `src/runner/tests.rs`).
4. **Run `cargo fmt --all` and `cargo clippy --all-targets --all-features --
   -D warnings`**, plus `ruff format` if you touched Python — same gates CI
   runs.
5. **Update `CHANGELOG.md`** under `## [Unreleased]` if your change is
   user-visible.
6. **Open a PR** against `main`. CI runs fmt, clippy, test, and the MSRV
   build-check on every push.
7. **Code review** by the Kovant AB maintainers. Squash-merge after
   approval + green CI.

## Adding a new mutation operator

1. Add a variant to `enum Operator` in `src/mutator/operators.rs`.
2. Add a `name()` arm. Use kebab-case; prefix `exp:` for experimental.
3. Add the variant to `Operator::all()` and bump the `all_covers_every_variant`
   test count.
4. Set `is_experimental()` if applicable.
5. Implement the visitor hook in `src/mutator/visitor.rs`:
   - **Table-driven** (op-swap style): add entries to the relevant
     `*_SWAPS` constant in `operators.rs` and the matching `for (orig, repl)
     in TABLE` loop in `visitor.rs` picks it up.
   - **Bespoke**: add a new arm to `visit_stmt` or `visit_expr` and call
     `self.push(Operator::Yours, range, "replacement")`.
6. Add a test in `operator_emission_tests` (`src/mutator/visitor/tests.rs`) proving
   the new operator fires on a representative Python snippet.
7. Add a row to `docs/reference/operators/stable.md` (or `experimental.md` /
   `parity.md`) and bump the operator counts; the
   `docs_stay_in_sync_with_operator_catalogue` test checks them. See
   [Adding an operator](docs/reference/internals/adding-operators.md).
8. The `fuzz/` target checks every mutant splices back into parseable Python
   (CI runs it via ClusterFuzzLite on PRs). To run it locally you need Linux,
   because the macOS linker rejects the sanitizer build:

   ```sh
   docker run --rm -v "$PWD":/src -w /src/fuzz rustlang/rust:nightly \
     sh -c 'cargo install cargo-fuzz && cargo fuzz run mutate -- -max_total_time=300'
   ```

## Adding a new filter

1. Create `src/filter/<name>.rs` implementing the `Filter` trait.
2. Register it in `src/filter/mod.rs::build_chain` at the appropriate
   cheap-to-expensive position.
3. Wire any CLI flags through `cli/mod.rs::FilterArgs` and
   `cli/build_config.rs`. Add equivalent `FileConfig` fields in
   `src/config/file.rs`.
4. Add its name to `CANONICAL_ORDER` in `src/filter/mod.rs` (the chain-order
   tests enforce it), and unit tests for the filter's `admits()` logic.
5. Document it in `docs/guides/filters.md`.

## Adding a new test runner

1. Create `src/runner/<name>.rs` implementing the `Runner` trait. Use
   `super::with_worker_mirror` and `super::apply_patch` for the per-worker
   project mirror.
2. Add a variant to `RunnerKind` in `src/config/mod.rs` (and the
   corresponding `RunnerCli` value-enum in `src/cli/mod.rs`).
3. Wire dispatch in `src/runner/mod.rs::build`.
4. Document it in `docs/reference/cli/run.md` (the `--runner` flag).

## Mutation testing fermut itself

fermut mutation-tests Python. Its own Rust source is mutation-tested by
[cargo-mutants](https://mutants.rs), configured in `.cargo/mutants.toml`.

```sh
cargo install cargo-mutants --locked

# Just what your branch changed — the run you actually want day to day.
# (--src-prefix/--dst-prefix matter; see the note below.)
cargo mutants --in-diff <(git diff --src-prefix=a/ --dst-prefix=b/ origin/main...)

# One module.
cargo mutants --file 'src/mutator/**'

# Whole crate: ~4300 mutants, hours. Overnight job, not an inner-loop one.
cargo mutants
```

Each mutant rebuilds the crate and reruns `cargo test --all-features`. Measured
on a 10-core machine over a 136-mutant run: **median 15s per mutant** (6.6s
build + 8.4s test), p90 37s, plus a one-off ~70s baseline build. Timeouts cost
the full 60s.

`--jobs N` runs N mutants at once, and each one still wants a couple of cores:
`CARGO_BUILD_JOBS=2 cargo mutants --jobs 4` is about the ceiling on 10 cores.
Going to `--jobs 6` without capping `CARGO_BUILD_JOBS` pushed load average past
40 and made each build **ten times slower** (67s instead of 6.6s) — oversubscribe
and you lose more than you gain.

One trap with `--in-diff`: if your git has `diff.mnemonicPrefix` or
`diff.noprefix` set, `git diff` emits `c/`…`w/` (or bare) path prefixes,
cargo-mutants matches no files, and the run reports a clean "No mutants to
filter" instead of an error. Force the prefixes it expects:

```sh
git diff --src-prefix=a/ --dst-prefix=b/ origin/main... > /tmp/pr.diff
cargo mutants --in-diff /tmp/pr.diff
```

Results land in `mutants.out/`: `caught.txt`, `missed.txt`, `timeout.txt`,
`unviable.txt`.

**A survivor in `missed.txt` is a question, not a defect.** Three honest answers:

1. The assertion is genuinely missing — add it. This is the case worth having
   the tool for.
2. The mutant is equivalent to the original, or changes only a log line or an
   error message we deliberately don't assert on. Leave it.
3. The whole file is untestable-by-design plumbing. Add it to `exclude_globs` in
   `.cargo/mutants.toml` with a comment saying why, rather than letting it drown
   the signal for everyone else.

`src/main.rs`, `src/cli/mod.rs`, `src/cli/watch.rs`, and `src/llm/client.rs` are
already excluded on those grounds.

### The score and the floor

The **mutation score** is `caught / (caught + missed)`, as a percentage.
Timeouts and unviable mutants are outside the denominator: an unviable mutant
never compiled and a timeout never reached a verdict, so neither answers "is
this line asserted on?". Leaving them out is also the forgiving direction —
they can't drag the score down.

The **floor** is a single number in `.github/mutants-floor.txt`. Two workflows
enforce it:

| Workflow | Runs | Scope | Fails when |
|---|---|---|---|
| `Mutants` | every PR | only the lines the PR changed | the diff has **≥10 scored mutants** and scores below the floor |
| `Mutants (weekly)` | Sunday 03:00 UTC, or on demand | the whole crate, in 16 shards | the crate scores below the floor — and it files an issue |

The weekly run skips itself when nothing that could move the score has changed
since the last run — `src/`, `Cargo.toml`, `Cargo.lock`, `.cargo/mutants.toml`,
the floor, and the scoring scripts. Most weeks that is the case, and a full run
is ~11 job-hours of billed runner time to re-derive last week's number. Dispatch
it manually (Actions → Mutants (weekly) → Run workflow) to force one.

**The weekly run is the real signal.** A PR-sized diff is a small denominator:
three mutants can only score 0, 33, 67 or 100%, which measures the shape of the
diff more than the quality of the tests. That is why the PR check ignores its
own number below ten scored mutants and leans on the weekly run to catch those
lines later, as part of the crate. What the PR gate is for is narrower: stopping
a large, thinly-tested change from walking the crate score down before anyone
sees it.

### When the PR check goes red

In descending order of how much you should want each one:

1. **Add the assertion.** Almost always the right answer, and the reason the
   tool is here.
2. **Exclude the mutant** — `exclude_re` (one mutant) or `exclude_globs` (a
   whole file) in `.cargo/mutants.toml`, with a comment saying why it can't be
   killed. This is the honest fix for an equivalent mutant: it drops out of the
   weekly denominator too, so the crate score stops counting something no test
   could reach.
3. **Label the PR `mutants-advisory`.** Downgrades the check to a warning for
   that PR. For the case where the judgement needs a human and shouldn't hold up
   the merge. GitHub reads labels when the run is triggered, so re-run the job
   after adding it.

What is *not* on the list is an assertion written to make the number go up. If
the only way to kill a mutant is a test that asserts on nothing anyone cares
about, that's option 2.

### Moving the floor

Seed it from a weekly run: take the measured score, subtract a few points of
headroom, commit that. `0` means unseeded and both gates are inert.

Raise it when the weekly run has cleared the higher value twice running. Lower
it only as a deliberate, reviewed decision in its own PR — never as the fix for
a red build. A drop is the thing the floor exists to show you.

## Style

- **Rustfmt**: `rustfmt.toml` is committed; CI rejects unformatted code.
- **Ruff**: Python is formatted with `ruff format` (config in
  `pyproject.toml`, version pinned in `.pre-commit-config.yaml`); the
  pre-commit CI job rejects unformatted code. Lint rules are not enforced.
- **Clippy**: `-D warnings`. No `#[allow]` annotations unless justified
  in-context. Don't use `#[allow]` to skip clippy lints — fix them.
- **Tracing**: prefer `tracing::info!` / `warn!` over `println!` for
  diagnostics. `println!` is for end-user output.
- **anyhow**: use for application errors. `thiserror` for typed errors that
  cross module boundaries.
- **No `unwrap()` in non-test code** unless the invariant is locally proven
  (e.g. just-built rayon pool).
- **No `#[allow(missing_docs)]`** on public items — every `pub` item in
  `lib.rs`'s module map deserves a doc comment.

## Commit messages

Prefer [Conventional Commits](https://www.conventionalcommits.org/):

```
feat(filter): add ruff lint pre-filter
fix(cache): hash short-circuit on missing file
docs: clarify --since vs --diff-only semantics
chore: bump dependabot weekly to monday
```

Type tags we use: `feat`, `fix`, `docs`, `refactor`, `perf`, `test`,
`ci`, `chore`, `deps`. The CHANGELOG generator will pick these up.

## Documentation

The site at <https://fermut.readthedocs.io/> is built from `docs/` with
[Zensical](https://zensical.org/), which reads `mkdocs.yml`. Strict mode is
on, so a broken link or a link to a renamed heading fails the build. Every
subcommand's flags must appear on its `docs/reference/cli/<cmd>.md` page;
`scripts/check-cli-docs.sh` checks that in CI. Preview locally:

```sh
uv pip install -r docs/requirements.txt
zensical serve
```

### Output schemas

The JSON Schemas and field tables under `docs/reference/schemas/` are
generated from the Rust output types (via `schemars`, test-only) and embedded
into `docs/reference/output-schemas.md` via snippets. Field descriptions are
the types' `///` doc comments, so write those for someone reading the JSON;
keep Rust-only notes in `//` comments. `cargo test` fails when a type drifts
from its committed files or a field has no description. Regenerate, then
commit the result; never edit those files by hand:

```sh
FERMUT_BLESS_SCHEMAS=1 cargo test --lib schema
```

## CHANGELOG

User-visible changes go under `## [Unreleased]` in `CHANGELOG.md`. Internal
refactors (no behavior change) do not need an entry. Format follows [Keep a
Changelog](https://keepachangelog.com/).

## Versioning

fermut follows [SemVer 2.0.0](https://semver.org/) for the user-facing
contract — see [VERSIONING.md](VERSIONING.md) for what's stable, what
counts as a breaking change, and the deprecation process. **TL;DR while
we're pre-1.0**: `0.MINOR` bumps may break, `0.MINOR.PATCH` bumps don't.

## Release process

Maintainers only.

```sh
# 1. Roll Unreleased → x.y.z in CHANGELOG.md.
# 2. Bump Cargo.toml `version` and the `fermut==` pins in
#    examples/github-actions/pr-gate.yml, examples/gitlab-ci/mr-gate.yml
#    and examples/jenkins/Jenkinsfile (a test enforces they match).
# 3. Open a release PR; merge after green CI.
# 4. Tag the merge commit:
git tag -a v0.2.0 -m "v0.2.0"
git push origin v0.2.0
# 5. .github/workflows/release.yml builds wheels for 5 targets, installs
#    each on its platform and runs examples/sample, then publishes them via
#    PyPI trusted publishing: a workflow_dispatch run goes to TestPyPI, and
#    a pushed v* tag publishes to public PyPI. A tag that doesn't match
#    Cargo.toml's version fails before publishing.
```

## Reporting issues

Use the GitHub issue templates. Include:

- `fermut bug-report` output (versions, environment, config, `doctor`)
- Minimal Python snippet that reproduces (or a public link)
- Full command line + output

For security issues, **do not** open a public issue. See
[SECURITY.md](SECURITY.md).

## License

By contributing, you agree your changes are dual-licensed under the same
terms as the rest of fermut: MIT OR Apache-2.0, at the user's option.
