<!-- Generated from the Rust type by `cargo test --lib schema`. Do not edit by hand; regenerate with FERMUT_BLESS_SCHEMAS=1. -->

## Score

Source: `fermut score --format json`

The latest comparable run against a baseline run. Baseline fields are absent when there is no comparable earlier run.

| Field | Type | Required | Description |
|---|---|---|---|
| `baseline_score` | number or null | no | The baseline run's score (`--baseline N` runs back). |
| `baseline_timestamp` | string or null | no | When the baseline run finished; absent without a baseline. |
| `delta` | number or null | no | `score - baseline_score`. |
| `killed` | integer | yes | Latest run's killed mutants. |
| `new_survivors` | array of string | yes | Mutants surviving now that weren't survivors in the baseline: killed then, or not tested then (such as code no test covered). Empty when either entry lacks recorded survivor ids. |
| `newly_excluded` | array of string | yes | Mutants the baseline reported as survivors that are now marked equivalent (a ledger entry or the equivalence check): they left the score without being killed. |
| `newly_killed` | array of string | yes | Mutants the baseline reported as survivors that are now killed (progress). |
| `regressed` | boolean | yes | True when the score dropped or a new survivor appeared vs the baseline: consider reverting the last change, unless `scored` rose because a test now covers new code. Always `false` without a baseline. |
| `score` | number | yes | Latest run's mutation score, percent. `100.0` (the placeholder) when `scored` is 0: check `scored` before treating it as a result. |
| `scored` | integer | yes | Mutants the latest run scored (killed + survived + timed out). `0` means nothing was tested and `score` carries no information. |
| `survived` | integer | yes | Latest run's surviving mutants. |
| `survivor_ids_compared` | boolean | no | Present only as `false`, when either run predates survivor ids in history: the id lists are then empty and `regressed` reflects the score alone. |
| `timed_out` | integer | yes | Latest run's timed-out mutants. |
| `timestamp` | string | yes | When the latest run finished (RFC 3339). |
