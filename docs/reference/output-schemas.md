# Output schemas

Generated field references and full [JSON Schemas](https://json-schema.org/)
(draft-07) for fermut's JSON outputs. For what the outputs are for, worked
examples, the `skipped` filter values and the compatibility promise, see
[JSON output](json.md).

Everything on this page is **generated from the Rust types that write the
output**. A test in the build regenerates these files and fails CI if a type
changes without the docs being refreshed, so the schemas track the code.
`explain --format json` and `baseline --format json` are not covered yet;
they are documented in prose only.

The schemas don't forbid unknown fields: a patch release may add optional
fields, and output from a newer fermut keeps validating. Each file is also
downloadable on its own: [`report.schema.json`](schemas/report.schema.json),
[`next.schema.json`](schemas/next.schema.json),
[`score.schema.json`](schemas/score.schema.json),
[`history-entry.schema.json`](schemas/history-entry.schema.json).

--8<-- "docs/reference/schemas/report.md"

??? note "Run report: full JSON Schema (draft-07)"

    ```json
    --8<-- "docs/reference/schemas/report.schema.json"
    ```

--8<-- "docs/reference/schemas/next.md"

??? note "Next: full JSON Schema (draft-07)"

    ```json
    --8<-- "docs/reference/schemas/next.schema.json"
    ```

--8<-- "docs/reference/schemas/score.md"

??? note "Score: full JSON Schema (draft-07)"

    ```json
    --8<-- "docs/reference/schemas/score.schema.json"
    ```

--8<-- "docs/reference/schemas/history-entry.md"

??? note "History entry: full JSON Schema (draft-07)"

    ```json
    --8<-- "docs/reference/schemas/history-entry.schema.json"
    ```
