# `fermut init`

Detect layout, write a config tuned to the repo.

```sh
fermut init [PATH] [--profile NAME] [--list-profiles]
            [--pyproject] [--force] [--ci SYSTEM] [--with-coverage]
            [--dry-run]
```

| Flag                | Default     | Effect                                                                                                   |
|---------------------|-------------|----------------------------------------------------------------------------------------------------------|
| `PATH`              | `.`         | Where to start the project-root walk.                                                                    |
| `--profile <name>`  | none        | Pre-seed with `pr-gate`, `nightly`, `local`, or `library`. See [Rolling out to a team](../../guides/projects.md#step-2-pick-a-profile). |
| `--list-profiles`   | off         | Print the profile catalogue and exit.                                                                     |
| `--pyproject`       | off         | Write `[tool.fermut]` into `pyproject.toml` instead of `fermut.toml`.                                     |
| `--force`           | off         | Overwrite an existing config block.                                                                       |
| `--ci <system>`     | none        | Also write a PR-gate CI file: `github` → `.github/workflows/fermut.yml`, `gitlab` → `.gitlab/fermut.yml` (add `include: - local: .gitlab/fermut.yml` to `.gitlab-ci.yml`), `jenkins` → `Jenkinsfile.fermut` (point a multibranch job's Script Path at it). Each is the matching file under [`examples/`](https://github.com/KovantAI/fermut/tree/main/examples). `--with-gha` still works as `--ci github`. |
| `--with-coverage`   | off         | Wire `coverage = ".coverage"` even when no coverage dep is detected.                                      |
| `--dry-run`         | off         | Print what would be written without touching the filesystem.                                              |
