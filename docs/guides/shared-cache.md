# Sharing the verdict cache in CI

A PR run is fast when it starts from `main`'s verdicts: every mutant whose
code and tests are unchanged is served from the cache instead of re-run
(see [Caching](../concepts/caching.md)). On GitHub the
[action](github-action.md) does this for you. This page shows the same
thing on other CI systems, or for laptops and agents.

> **Not CI-tested by fermut.** fermut's own CI runs on GitHub Actions. The
> object-store script was run locally against a fake store; the GitLab,
> Jenkins, CircleCI and Azure snippets use those systems' documented
> features but haven't been run by the maintainers. Adapt names, images and
> credentials to your setup.

## What to share

Everything lives in `.fermut/` at the project root:

| File | Needed | What it gives |
|---|---|---|
| `cache.json` | yes | The verdicts |
| `kill-order.json` | no | Smart test ordering's kill history: faster runs |
| `flaky.json` | no | Tests seen to flake |

A cache is a few MB at most: the largest we've measured, 12.5k mutants,
is 12.6 MB of JSON and 1.8 MB gzipped. One file per branch is enough.

It's safe to restore an old or foreign cache. Each entry is keyed on the
code and tests it depends on, the interpreter and the run settings, so an
entry that no longer applies is a miss, never a wrong verdict. A cache from
another OS or Python version just misses.

## The model

1. **`main` publishes.** After its run, the `main` job publishes `.fermut/`
   under a key for `main`, even when the run failed or timed out.
2. **A PR fetches.** It tries its own branch's cache, then `main`'s, then
   starts cold. A missing cache is never an error.
3. **A PR may publish to its own branch's key**, never to `main`'s.

Two things make step 1 work after a failure:

- A run that was killed before it finished never writes `cache.json`;
  its verdicts are in `cache.journal`. Fold the journal in before
  publishing:
  ```sh
  fermut cache merge -o .fermut/cache.json .fermut/cache.json
  ```
- Run the publish step when the job fails too (`when: always`,
  `post { always { ... } }`, and so on). A job killed by its CI's time
  limit may skip even those steps; cap the run with
  [`--max-time`](../reference/cli/run.md#time-boxed-runs-max-time) a few
  minutes under the limit so it stops on its own.

## Nightly gradual run

`--gradual` and `fermut cache report` need a fermut release newer than 0.11.0.

When a full sweep doesn't fit in one night,
[`--gradual`](../reference/cli/run.md#gradual-runs-gradual) spreads it over
several. Each night tests the next folders, and once every mutant has a
verdict, re-runs the oldest ones. It only gets anywhere if each night starts
from the last night's cache, so:

- **Save under a new key every run**, and restore the newest by prefix.
  GitHub never overwrites a cache: with a key made from the sources, a night
  with no new commits saves nothing and the next one repeats its work.
- **Save even when the run fails**, and use `--no-fail`: the score covers
  only part of the project until the last folder is done.
- **Keep `--max-time` well under the job's time limit.** It caps the testing
  phase only; the install, coverage and baseline come on top.
- **Keep the settings fixed.** A changed timeout or Python version, for
  example, makes every cached verdict a miss.
- **Run one at a time.** Two overlapping runs test the same mutants.

Each run's report covers the cached verdicts too, so its score is the score so
far. `time-budget` in the summary's `skipped` count is what's left to test. To
gate on it, or to report without a run, use
[`fermut cache report`](../reference/cli/cache.md#accumulated-report).

### Parts on different machines

Jobs that each mutate one folder (`fermut run src/billing` here, `src/auth`
there) add up with `fermut cache merge`. They need no shared `.coverage`, but
each must measure the **whole** source root, not just its folder:

```sh
fermut coverage --source src    # the same on every machine
fermut run src/billing --coverage .coverage --no-fail
```

A verdict's key covers the code its tests run, as far as the database measured
it. Databases measured over different folders give different keys, and none of
the merged verdicts would be reused.

### GitHub, packaged actions

Pass the flags to the [sharded sweep](github-action.md#sharded-full-sweep).
Its shards share one verdict cache, saved under a new key every run:

```yaml
name: Mutation (gradual)
on:
  schedule:
    - cron: "0 3 * * *"
  workflow_dispatch:

concurrency:
  group: fermut-gradual

permissions:
  contents: read

jobs:
  # `warm` as in the sharded sweep
  shard:
    needs: warm
    strategy:
      fail-fast: false
      matrix:
        shard: [1, 2]
    runs-on: ubuntu-latest
    timeout-minutes: 90
    steps:
      - uses: actions/checkout@<sha>
      - uses: KovantAI/fermut/sweep@<tag>
        with:
          shard: ${{ matrix.shard }}/2
          args: --gradual --max-time 3000

  merge:
    needs: shard
    if: ${{ always() }}            # keep the verdicts of the shards that finished
    runs-on: ubuntu-latest
    steps:
      - uses: KovantAI/fermut/merge@<tag>
        with:
          blocking: "false"        # a partial score shouldn't gate
```

For a single job, leave out `shard` and the `warm` and `merge` jobs, and give
`sweep` the `blocking: "false"`. Leave out the `leftovers` job either way: the
next night is the leftover run.

### GitHub, hand-written

The [nightly recipe](integrations.md#pr-gate-nightly) already restores and
saves the cache this way. Only its run step changes:

```yaml
      - name: gradual sweep
        run: |
          uv tool run fermut run src/ \
              --tests tests/ \
              --coverage .coverage \
              --no-diff-only \
              --ops "" \
              --timeout 60 \
              --gradual --max-time 7200 --no-fail \
              --markdown nightly-report.md \
              --json nightly.json \
              --trend
```

The PR gate in the same guide falls back to this cache. It reuses a verdict
only when it runs with the same settings, so drop `--timeout 60` here, or add
it there, if you want PRs to start from the nightly's verdicts.

### GitLab

```yaml
fermut-gradual:
  image: python:3.12
  rules:
    - if: $CI_PIPELINE_SOURCE == "schedule"
  resource_group: fermut-gradual   # one at a time
  timeout: 2h
  cache:
    key: fermut-$CI_COMMIT_REF_SLUG   # the key the MR gate falls back to
    paths: [.fermut/]
    when: always
  script:
    - pip install fermut pytest coverage pytest-cov -e .
    - fermut coverage
    - fermut run src/ --tests tests/ --no-diff-only
        --gradual --max-time 5400 --no-fail --json report.json
  after_script:
    - fermut cache merge -o .fermut/cache.json .fermut/cache.json || true
  artifacts:
    when: always
    paths: [report.json]
```

GitLab overwrites a cache in place, so one key is enough. To shard it, add
`--gradual` to the [sharded sweep](#sharded-sweep) below.

On other systems, add `--gradual --max-time <SECS> --no-fail` to a scheduled
job that restores and saves the cache as shown in its section.

## Security

A cache someone can write to can hide survivors: a forged `killed` entry
reads as a kill. So:

- **Only `main`'s jobs get write access** to `main`'s key. Jobs for PRs,
  especially from forks, get read-only access or none.
- **Sign the cache.** Set
  [`FERMUT_CACHE_KEY`](../reference/environment-variables.md) as a secret on
  the jobs that write. A reader that also has the key drops any entry
  that fails verification. A reader without it (a fork PR) can't check
  signatures and relies on who can write the store.

- **Share only the files in the table above** through a store others can
  write to. `ty-cache.json`, which remembers the mutants `ty` rejects, is
  checked only by a job that has `FERMUT_CACHE_KEY`: without the key, a forged
  entry skips a mutant without testing it.

The cache holds file paths, test node ids and hashes, not source code.

## GitLab CI

### MR gate: the `cache:` keyword

The [MR gate recipe](ci-gitlab-jenkins.md#merge-request-gate) already does
this with `cache:fallback_keys`. GitLab keeps caches on the runner unless
your runners use a [distributed cache](https://docs.gitlab.com/runner/configuration/autoscale/#distributed-runners-caching);
add `when: always` so a failed run's verdicts are kept too:

```yaml
  cache:
    key: fermut-$CI_COMMIT_REF_SLUG
    fallback_keys: [fermut-$CI_DEFAULT_BRANCH]
    paths: [.fermut/]
    when: always
  script:
    - ...
    - fermut run ...
  after_script:
    - fermut cache merge -o .fermut/cache.json .fermut/cache.json || true
```

### MR gate: `main`'s artifacts

When runners don't share caches, use the artifacts of `main`'s last
successful pipeline instead. Artifacts are stored by GitLab, not the runner.

```yaml
fermut-main:                       # on the default branch
  rules:
    - if: $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH
  script:
    - pip install fermut pytest coverage pytest-cov -e .
    - fermut coverage
    - fermut run src/ --tests tests/ --no-diff-only --max-time 3000 --no-fail --json report.json
  after_script:
    - fermut cache merge -o .fermut/cache.json .fermut/cache.json || true
  artifacts:
    when: always
    expire_in: 30 days
    paths: [.fermut/cache.json, .fermut/kill-order.json, .fermut/flaky.json]

fermut-mr:
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event"
  before_script:
    - >
      curl -sfL -H "JOB-TOKEN: $CI_JOB_TOKEN" -o main-cache.zip
      "$CI_API_V4_URL/projects/$CI_PROJECT_ID/jobs/artifacts/$CI_DEFAULT_BRANCH/download?job=fermut-main"
      && unzip -oq main-cache.zip || echo "no cache from $CI_DEFAULT_BRANCH; starting cold"
  script:
    - ...                          # the MR gate recipe
```

### Sharded sweep

Each shard tests a different slice of the mutants, so give the shards
**one** shared cache rather than one each (a shard's own cache is no use
after the shard count changes). Each shard writes its verdicts to its own
folder with `--cache-path`, so the artifacts don't overwrite each other.
The merge job combines them with `fermut cache merge` and saves the result
for the next run:

```yaml
fermut-shard:
  parallel: 4
  cache:
    key: fermut-verdicts-pooled
    paths: [pooled/]
    policy: pull                   # shards only read it
  script:
    - pip install fermut pytest coverage pytest-cov -e .
    - mkdir -p "verdicts/$CI_NODE_INDEX"
    - cp pooled/cache.json "verdicts/$CI_NODE_INDEX/" 2>/dev/null || true
    - fermut coverage
    - fermut run src/ --tests tests/ --shard "$CI_NODE_INDEX/$CI_NODE_TOTAL"
        --cache-path "verdicts/$CI_NODE_INDEX/cache.json"
        --max-time 3000 --no-diff-only --no-fail --json "shard-$CI_NODE_INDEX.json"
  artifacts:
    when: always                   # a failed shard's verdicts still count
    paths: ["shard-*.json", "verdicts/"]

fermut-merge:
  needs: [fermut-shard]
  when: always                     # pool verdicts even when a shard failed
  cache:
    key: fermut-verdicts-pooled
    paths: [pooled/]
    policy: push
    when: always
  script:
    - pip install fermut
    # First, so a refused merge below still saves the pooled cache.
    - fermut cache merge -o pooled/cache.json $(printf '%scache.json ' verdicts/*/)
    - fermut merge shard-*.json --expect-shards 4 --json merged.json
```

`fermut merge --expect-shards` still refuses a missing shard, so
`when: always` can't publish a partial score.

## Jenkins

For a multibranch pipeline: branch builds archive `.fermut/`, PR builds
copy it from the `main` job with the
[Copy Artifact](https://plugins.jenkins.io/copyartifact/) plugin.

```groovy
pipeline {
  agent { docker { image 'python:3.12' } }
  options {
    // Lets other branches' builds (PRs) copy this job's artifacts.
    copyArtifactPermission('*')
  }
  stages {
    stage('Restore cache') {
      steps {
        script {
          def parent = env.JOB_NAME.substring(0, env.JOB_NAME.lastIndexOf('/'))
          def from = env.CHANGE_ID ? 'main' : env.BRANCH_NAME
          copyArtifacts(projectName: "${parent}/${from}", selector: lastCompleted(),
                        filter: '.fermut/*.json', optional: true)
        }
      }
    }
    // ... Install / Coverage / Mutation stages from the Jenkins recipe ...
  }
  post {
    always {
      sh 'fermut cache merge -o .fermut/cache.json .fermut/cache.json || true'
      // Only branch builds publish: a PR's cache stays with its build.
      script {
        if (!env.CHANGE_ID) {
          archiveArtifacts artifacts: '.fermut/cache.json, .fermut/kill-order.json, .fermut/flaky.json',
                           allowEmptyArchive: true
        }
      }
    }
  }
}
```

`lastCompleted()` includes `main` builds that failed the gate; their
verdicts are as good as a passing build's. Jenkins keeps artifacts per
build, so set a build discarder (`buildDiscarder(logRotator(numToKeepStr: '10'))`).
On agents that keep a workspace between builds, nothing is needed: `.fermut/`
stays.

## CircleCI

CircleCI caches can't be overwritten, so the key carries the revision and
a timestamp, and restores match by prefix: own branch first, then `main`.

```yaml
steps:
  - checkout
  - restore_cache:
      keys:
        - fermut-v1-{{ .Branch }}-
        - fermut-v1-main-
  - run: fermut run src/ --tests tests/ --max-time 3000 --no-fail --json report.json
  - run:
      name: Fold the cache journal
      when: always
      command: fermut cache merge -o .fermut/cache.json .fermut/cache.json
  - save_cache:
      when: always
      key: fermut-v1-{{ .Branch }}-{{ .Revision }}-{{ epoch }}
      paths: [.fermut]
```

Bump `v1` to start over.

## Azure Pipelines

`Cache@2` restores by prefix. Pipelines for a PR can read caches from the
target branch.

```yaml
steps:
  - task: Cache@2
    inputs:
      key: 'fermut | "$(Agent.OS)" | "$(Build.SourceBranch)" | "$(Build.BuildId)"'
      restoreKeys: |
        fermut | "$(Agent.OS)" | "$(Build.SourceBranch)"
        fermut | "$(Agent.OS)" | "refs/heads/main"
      path: .fermut
  - script: fermut run src/ --tests tests/ --max-time 3000 --no-fail --json report.json
  - script: fermut cache merge -o .fermut/cache.json .fermut/cache.json
    condition: always()
```

`Cache@2` saves in the job's post step, and only when the job
succeeded. Run the gate as its own later job, or with `--no-fail`, so a
failing gate doesn't throw the verdicts away.

## Object storage: Buildkite, Bitbucket, laptops, anything else

When the CI has no cache that falls back from one branch to another
(Bitbucket's caches don't, Buildkite has none built in), keep the cache in a
bucket. Fetch and publish a gzipped tarball under `fermut/<project>/<branch>`:

```bash
# fermut-cache.sh fetch|publish — set GET and PUT for your store, e.g.
#   S3:         GET='aws s3 cp'           PUT='aws s3 cp'
#   GCS:        GET='gcloud storage cp'   PUT='gcloud storage cp'
#   shared dir: GET='cp'                  PUT='cp'  (create $STORE/<branch>/ first)
# with STORE (s3://bucket/fermut/myproj), BRANCH and MAIN (default main).
set -u
tgz="${TMPDIR:-/tmp}/fermut-cache.tgz"
case "$1" in
  fetch)
    mkdir -p .fermut
    for ref in "$BRANCH" "${MAIN:-main}"; do
      if $GET "$STORE/$ref/cache.tgz" "$tgz" 2>/dev/null; then
        tar -xzf "$tgz" -C .fermut && echo "fermut cache from $ref" && exit 0
      fi
    done
    echo "no fermut cache; starting cold" ;;
  publish)
    [ -n "${CAN_PUBLISH:-}" ] || { echo "not publishing (read-only job)"; exit 0; }
    fermut cache merge -o .fermut/cache.json .fermut/cache.json
    files=$(cd .fermut && ls cache.json kill-order.json flaky.json 2>/dev/null)
    tar -czf "$tgz" -C .fermut $files && $PUT "$tgz" "$STORE/$BRANCH/cache.tgz" ;;
esac
```

Call `fetch` before `fermut run` and `publish` after it, even when the run
failed. Set `CAN_PUBLISH=1` only on jobs that hold write credentials:
`main` for `main`'s key, and a PR only for its own branch. For Azure Blob,
use `az storage blob download/upload --file`. A bucket lifecycle rule that
deletes branch keys after a few weeks keeps the store small; `main`'s key is
overwritten each time.

For a sharded run, have each shard publish to `$STORE/$BRANCH/shard-<i>.tgz`
instead, and a final job fetch them all, combine them with
`fermut cache merge -o .fermut/cache.json shard-*/cache.json`, and publish
the result as the branch's `cache.tgz`, as the
[GitLab sharded recipe](#sharded-sweep) does.
