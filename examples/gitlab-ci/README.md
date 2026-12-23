# fermut · GitLab CI examples

| File | Trigger | Purpose |
|------|---------|---------|
| [`mr-gate.yml`](mr-gate.yml) | every merge request | Fail the job if a mutant survives on changed lines. Survivors show in the MR Code Quality and test widgets; optional MR note. |

`fermut init --ci gitlab` writes `mr-gate.yml` to `.gitlab/fermut.yml`;
include it from `.gitlab-ci.yml`. Sharded nightly sweeps:
[GitLab CI and Jenkins](../../docs/guides/ci-gitlab-jenkins.md).
