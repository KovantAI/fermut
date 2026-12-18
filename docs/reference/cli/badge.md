# `fermut badge`

Write a [Shields endpoint](https://shields.io/badges/endpoint-badge) badge
for the mutation score.

```sh
fermut badge [--report <PATH> | --score <PERCENT>] [--label <TEXT>] [-o <PATH>]
```

| Flag              | Effect                                                                    |
|-------------------|---------------------------------------------------------------------------|
| `--report <PATH>` | Report to read the score from. Default `.fermut/last.json`.               |
| `--score <F>`     | Use this score instead, e.g. the trend action's `score` output.           |
| `--label <TEXT>`  | Left-hand text. Default `mutation`.                                       |
| `-o, --output`    | Write to a file instead of stdout.                                        |

```json
{"schemaVersion":1,"label":"mutation","message":"86.4%","color":"green"}
```

Colour: `brightgreen` ≥ 90, `green` ≥ 80, `yellow` ≥ 70, `red` below. A
run that scored no mutants shows a grey `N/A`, not 100%.

Serve the file somewhere public and point the README at it:

```markdown
![mutation](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/<org>/<repo>/badges/mutation.json)
```

See [Evaluating](../../getting-started/evaluating.md) for a workflow that
pushes it to an orphan `badges` branch.
