#!/usr/bin/env bash
# Installs fermut from PyPI with uv. An empty version follows the action ref:
# `@v0.10.0` → fermut 0.10.0; a commit SHA → the version in that commit's
# Cargo.toml, so a dependabot SHA bump moves fermut with it; any other ref (a
# branch) → the latest release. "latest" always installs the latest release.
# "project" installs nothing; resolve-env.sh then finds the project's own fermut.
#
# env: VERSION     fermut-version input
#      ACTION_REF  github.action_ref
# out: spec
source "$(dirname "$0")/lib.sh"

if [ "$VERSION" = "project" ]; then
  echo "Using the project's fermut; resolved after install."
  out spec project
  exit 0
fi
if [ "$VERSION" = "latest" ]; then
  VERSION=""
elif [ -z "$VERSION" ] && [[ "$ACTION_REF" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
  VERSION="${BASH_REMATCH[1]}"
elif [ -z "$VERSION" ] && [[ "$ACTION_REF" =~ ^[0-9a-f]{40}$ ]]; then
  VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$(dirname "$0")/../../Cargo.toml" | head -n1)"
fi
spec="fermut${VERSION:+==$VERSION}"
echo "Installing $spec"
uv tool install --quiet "$spec"
out spec "$spec"
