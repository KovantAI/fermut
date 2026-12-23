# Docker image

Each release after 0.10.0 publishes a CI image to
`ghcr.io/kovantai/fermut`, for `linux/amd64` and `linux/arm64`:

| Tag       | Points at                                   |
|-----------|---------------------------------------------|
| `X.Y.Z`   | that release (pin this in CI)               |
| `X.Y`     | the latest patch of `X.Y`                   |
| `latest`  | the latest non-prerelease                   |

The image holds:

- fermut, installed from the same wheel the release publishes to PyPI
- Python 3.12
- [uv](https://docs.astral.sh/uv/)
- git, which `--diff-only` and `--since` need

ty runs embedded in fermut, so the image doesn't need a separate ty
binary.

Your tests still run in your project's own environment. Install your
project with `pytest`, `coverage` and `pytest-cov` into `.venv` when the
job starts; fermut finds `.venv` on its own. If the project asks for a
different Python, `uv sync` downloads it.

The image has no entrypoint, so CI systems can run shell scripts in it.

## GitLab CI

```yaml
fermut:
  image: ghcr.io/kovantai/fermut:X.Y.Z
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event"
  variables:
    GIT_DEPTH: 0                         # full history so --diff-only finds the merge base
  cache:
    key: fermut-$CI_COMMIT_REF_SLUG
    fallback_keys: [fermut-$CI_DEFAULT_BRANCH]
    paths: [.fermut/]
  script:
    - uv sync --dev                      # project + pytest, coverage, pytest-cov
    - git fetch origin "$CI_MERGE_REQUEST_TARGET_BRANCH_NAME"
    - fermut coverage
    - fermut run src/ --tests tests/
        --diff-only "origin/$CI_MERGE_REQUEST_TARGET_BRANCH_NAME" --max-time 900
```

For exit codes, the MR note and sharded sweeps, see
[GitLab CI and Jenkins](ci-gitlab-jenkins.md). Those recipes work the
same way in this image.

## Jenkins

```groovy
pipeline {
  agent { docker { image 'ghcr.io/kovantai/fermut:X.Y.Z' } }
  stages {
    stage('fermut') {
      steps {
        sh 'uv sync --dev'
        sh 'fermut coverage'
        sh 'fermut run src/ --tests tests/ --diff-only origin/main --max-time 900'
      }
    }
  }
}
```

## Running as a non-root user

Jenkins and some GitLab runners start the container with your
workspace's uid, which has no home directory. The image is set up for
this:

- uv's cache is in `/tmp/uv-cache`.
- git trusts every directory (`safe.directory = *`). Without this, git
  refuses a checkout owned by another uid, and `--diff-only` sees no
  changes.

## Local use

```sh
docker run --rm -v "$PWD:/work" -w /work ghcr.io/kovantai/fermut:X.Y.Z \
  sh -c 'uv sync --dev && fermut coverage && fermut run src/'
```

## Verify the image

The release attests each image's build provenance:

```sh
gh attestation verify oci://ghcr.io/kovantai/fermut:X.Y.Z --owner KovantAI
```

## Build it yourself

The Dockerfile installs fermut from wheels in the build context, not
from PyPI:

```sh
pip download fermut==X.Y.Z --no-deps --only-binary=:all: \
  --platform manylinux_2_17_x86_64 --python-version 3.12 -d dist/
docker build -f docker/Dockerfile dist/
```
