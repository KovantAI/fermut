<!-- Generated from the Rust type by `cargo test --lib schema`. Do not edit by hand; regenerate with FERMUT_BLESS_SCHEMAS=1. -->

## History entry

Source: one line of `.fermut/history.jsonl`

One recorded run: one line of `.fermut/history.jsonl`, read by `trend`, `score` and `dashboard`.

| Field | Type | Required | Description |
|---|---|---|---|
| `baseline` | boolean | no | `true` on the entry `fermut baseline` writes: run zero of the trend. |
| `config_hash` | string or null | no | As in the run report: runs are compared only with runs of the same hash and `fermut_version`. |
| `duration_ms` | integer or null | no | Wall time of the run in milliseconds. Absent from old entries. |
| `equivalent` | integer | yes | Mutants with status `equivalent`. |
| `errored` | integer | yes | Mutants with status `error`. |
| `excluded_ids` | array of string or null | no | Ids of the mutants marked equivalent (a ledger entry or the equivalence check): out of the score, neither killed nor surviving. Absent from old entries. |
| `fermut_version` | string or null | no | fermut release that produced this entry, so a score shift can be put down to a tool upgrade rather than a code change. |
| `git_branch` | string or null | no | Current git branch, when known. |
| `git_sha` | string or null | no | Short git sha of the checkout, when it is a git repo. |
| `killed` | integer | yes | Mutants with status `killed`. |
| `mutation_score` | number | yes | `(killed + timed_out) / scored` in percent, not rounded. A placeholder `100.0` when nothing was scored. |
| `partial` | boolean | no | `true` when `--max-time` ran out before every mutant was tested. Partial runs score a timing-dependent subset, so they are never compared. |
| `projects` | array of ProjectSummary | no | On an aggregated merge's entry: per-project counts, each with its own `config_hash` scoping that project's trend. |
| `skipped` | integer | yes | Mutants with status `skipped`. |
| `survived` | integer | yes | Mutants with status `survived`. |
| `survivor_ids` | array of string or null | no | Ids of the surviving mutants, which `fermut score` diffs between runs. Empty when the run had none; absent from old entries. |
| `timed_out` | integer | yes | Mutants with status `timed_out`. |
| `timestamp` | string | yes | When the run finished (RFC 3339, UTC). |
| `total` | integer or null | no | Mutants in the run, `equivalent` excluded. Absent from old entries. |
| `v` | integer | yes | Entry schema version, currently `1`. Raised only by a breaking change. |

### ProjectSummary (History entry)

One project's slice of an aggregated (`fermut merge DIR=REPORT`) report.

| Field | Type | Required | Description |
|---|---|---|---|
| `config_hash` | string or null | yes | The project's own `config_hash`, so its trend stays comparable when another project's config changes. |
| `dir` | string | yes | Repo-relative project root, as given on the merge command line. |
| `equivalent` | integer | yes | Mutants with status `equivalent`. |
| `errored` | integer | yes | Mutants with status `error`. |
| `inferred_killed` | integer | yes | Of `killed`, how many were inferred rather than run (`--only-dominators`). |
| `killed` | integer | yes | Mutants with status `killed`. |
| `skipped` | integer | yes | Mutants with status `skipped`. |
| `survived` | integer | yes | Mutants with status `survived`. |
| `timed_out` | integer | yes | Mutants with status `timed_out`. |
