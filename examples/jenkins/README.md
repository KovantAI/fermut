# fermut · Jenkins examples

| File | Trigger | Purpose |
|------|---------|---------|
| [`Jenkinsfile`](Jenkinsfile) | multibranch: PR and branch builds | PR builds mutate changed lines, branch builds sweep everything. Survivors show as failed tests via the JUnit plugin. |

`fermut init --ci jenkins` writes it as `Jenkinsfile.fermut`; point a
multibranch job's Script Path at it. More: [GitLab CI and
Jenkins](../../docs/guides/ci-gitlab-jenkins.md).
