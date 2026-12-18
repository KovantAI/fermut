<!-- Generated from the Rust type by `cargo test --lib schema`. Do not edit by hand; regenerate with FERMUT_BLESS_SCHEMAS=1. -->

## Next

Source: `fermut next` (JSON is the default format)

An array of NextEntry.

### Ease

How directly a test can observe this operator's change.

One of: `low`, `medium`, `high`.

### NextEntry

One cluster: a representative survivor and the other survivors in the same `(file, operator)`, each within 2 lines of a neighbour.

| Field | Type | Required | Description |
|---|---|---|---|
| `cluster_size` | integer | yes | How many survivors share this `(file, operator)` — the representative included. `1` means a lone survivor. |
| `coverage_selected` | boolean | yes | Whether the run used coverage selection. When `false`, the report had no coverage data, so a high-`ease` survivor may sit on an unexecuted line and need a brand-new test, not just a stronger assertion — the same caveat the `human` format prints. Set per run, identical across entries; carried here so the JSON (default, agent-facing) format doesn't drop the signal. |
| `ease` | Ease | yes | How directly a test can observe this operator's change. |
| `file` | string | yes | Source file, as in the run report. |
| `hint` | string | yes | Operator-specific tip on how to kill it (shared with `fermut explain`). |
| `id` | string | yes | The representative survivor's id, as in the run report. |
| `key` | string | yes | The survivor's key, relative to the project root: survives edits elsewhere in the file. Pass it to `run --mutant`, `explain`, `show`. |
| `line` | integer | yes | 1-based line of the mutation. |
| `max_gain_pts` | number | yes | Points the score gains if one test kills every mutant in the cluster (`cluster_size / denom`). The ceiling — realised only if the co-kill guess holds. Equals `min_gain_pts` for a lone survivor. Rounded to one decimal. |
| `min_gain_pts` | number | yes | Points the run's score gains from killing the representative alone (`1 / denom`). The floor — one test, one guaranteed kill. Rounded to one decimal. |
| `operator` | string | yes | Operator name, keeping the `exp:` / `parity:` prefix (as `explain` does). |
| `original` | string | yes | The replaced text. |
| `rank` | integer | yes | `1` = write this test first. |
| `replacement` | string | yes | What replaced it. |
| `sibling_ids` | array of string | yes | Other survivor ids in the same cluster (excludes `id`). A test written for the representative often kills these too. |
| `subsumed_ids` | array of string | yes | Survivors at the representative's compare / `and`-`or` site that it subsumes: a test that kills the representative kills these too, by the region model rather than by guess. Counted in both gain bounds. |
