# Files written by fermut 0.9.3

Real output of the PyPI `fermut==0.9.3` wheel on `examples/sample`, read by
`reads_files_written_by_0_9_3` in `tests/e2e.rs` to keep the upgrade promise in
VERSIONING.md. Don't edit them by hand; add a new `v<X.Y.Z>/` folder for a
newer release instead.

The project's absolute path is written `@ROOT@`; the test substitutes its temp
copy of the sample.

| file | made by |
|---|---|
| `last.json`, `cache.json`, `history.jsonl` (2 runs), `kill-order.json` | `fermut run src --tests tests --no-ty-filter`, twice |
| `last.json` | then overwritten by the same run with `--no-cache --no-history --json` |
| `shard-1.json`, `shard-2.json` | the same run with `--shard i/2 --no-cache --no-history --json` |

Regenerate (only for a new folder):

```sh
uv venv /tmp/v && VIRTUAL_ENV=/tmp/v uv pip install fermut==X.Y.Z
cp -R examples/sample /tmp/s && cd /tmp/s   # a Python with pytest on --python
/tmp/v/bin/fermut run src --tests tests --no-ty-filter --python <py>   # ×2
/tmp/v/bin/fermut run src --tests tests --no-ty-filter --python <py> --no-cache --no-history --shard 1/2 --json shard-1.json
/tmp/v/bin/fermut run src --tests tests --no-ty-filter --python <py> --no-cache --no-history --shard 2/2 --json shard-2.json
/tmp/v/bin/fermut run src --tests tests --no-ty-filter --python <py> --no-cache --no-history --json .fermut/last.json
sed -i "" "s#/private$PWD#@ROOT@#g; s#$PWD#@ROOT@#g" .fermut/* shard-*.json
```
