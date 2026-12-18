# `fermut bug-report`

Write one Markdown document to attach to a bug report.

```sh
fermut bug-report [PATH] [-o <PATH>]
```

| Flag           | Effect                                               |
|----------------|------------------------------------------------------|
| `PATH`         | Project to describe, as for `fermut run`. Default `.`. |
| `-o, --output` | Write to a file instead of stdout.                   |

Sections:

- **Version**: `fermut --version` (release, git commit, ruff pin).
- **Environment**: the `env` block a run would write to its report (OS, the
  Python the tests run on, pytest, coverage and every installed pytest
  plugin; see [JSON](../json.md#top-level)).
- **Effective config**: the settings `fermut run PATH` would use, after
  `fermut.toml` / `[tool.fermut]` and defaults.
- **doctor**: [`fermut doctor --format json`](doctor.md).
- **.fermut/**: each file with its size.
- **Last run**: summary, `config_hash`, duration and `env` from
  `.fermut/last.json`.

A section that fails (say, a broken config) says why, and the rest still
render.

Your home directory is written as `~`, and `--pytest-arg` values and
`KEY=VALUE` arguments in the command line are masked as `***`. The report
still holds project paths and your config: read it before posting.

To include a log, rerun the failing command with `-v` and send its stderr
to a file: `fermut -v run ... 2> run.log`.
