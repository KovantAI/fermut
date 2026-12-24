#!/usr/bin/env bash
# Validates inputs and prepares the report directory.
#
# env: BOOL_<name>  every boolean input, checked to be exactly true/false
#      FAIL_UNDER   optional score threshold
#      REGRESSION   optional regression threshold in points (trend/ only)
#      MAX_ERRORED  optional errored-mutant ceiling (trend/ only)
#      WD           working directory (optional)
#      PROJECT      optional repo-relative project of a monorepo aggregate
#                   (sweep/ only): becomes the working directory and names
#                   the artifact `<ARTIFACT>-proj-<slug>[-shard-i-of-n]`
#      SHARD        optional "i/n"
#      LEFTOVERS    "true": the leftover wave of a shard matrix (sweep/ only),
#                   artifact `<ARTIFACT>-shard-leftover`
#      ARTIFACT     report artifact name
#      BRANCH       default branch, when the action needs one (trend/ only)
# out: out, out_abs, artifact, wd, scope
#      pooled             "true" for a shard, project or leftover run: its
#                         verdicts are pooled by merge/trend (verdicts.sh)
#      pool               that pool's name: "proj-<slug>", else "root"
#      verdicts_artifact  `<ARTIFACT>-verdicts<suffix>`, suffix as `artifact`
source "$(dirname "$0")/lib.sh"

for var in $(compgen -v BOOL_ || true); do
  name="${var#BOOL_}"
  check_bool "${name//_/-}" "${!var}"
done
check_fail_under "${FAIL_UNDER:-}"
if [ -n "${REGRESSION:-}" ] && ! [[ "$REGRESSION" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
  die "fail-on-regression must be a non-negative number of score points, got \"$REGRESSION\"."
fi
if [ -n "${MAX_ERRORED:-}" ] && ! [[ "$MAX_ERRORED" =~ ^[0-9]+$|^[0-9]+(\.[0-9]+)?%$ ]]; then
  die "max-errored must be a non-negative integer or a percentage like \"0.5%\", got \"$MAX_ERRORED\"."
fi

if [ -n "${BRANCH+x}" ] && [ -z "$BRANCH" ]; then
  die "Cannot infer the default branch on a ${GITHUB_EVENT_NAME:-unknown} event. Set default-branch."
fi

if [ -n "${WD:-}" ] && [ ! -d "$WD" ]; then
  die "working-directory \"$WD\" does not exist. Did you forget actions/checkout?"
fi

artifact="$ARTIFACT"
wd="${WD:-.}"
scope=""
if [ -n "${PROJECT:-}" ]; then
  [ "$wd" = "." ] || die "Set project or working-directory, not both: project is the working directory."
  PROJECT="${PROJECT%/}"
  [[ "$PROJECT" != /* && "/$PROJECT/" != */../* ]] \
    || die "project must be a repo-relative path without \"..\", got \"$PROJECT\"."
  [ -d "$PROJECT" ] || die "project \"$PROJECT\" does not exist. Did you forget actions/checkout?"
  wd="$PROJECT"
  scope="proj-$(project_slug "$PROJECT")"
  artifact="$ARTIFACT-$scope"
fi
if [ -n "${SHARD:-}" ]; then
  [[ "$SHARD" =~ ^[1-9][0-9]*/[1-9][0-9]*$ ]] || die "shard must look like \"i/n\", got \"$SHARD\"."
  [ "${SHARD%/*}" -le "${SHARD#*/}" ] || die "shard index ${SHARD%/*} exceeds total ${SHARD#*/}."
  artifact="$artifact-shard-${SHARD%/*}-of-${SHARD#*/}"
fi
if [ "${LEFTOVERS:-false}" = "true" ]; then
  [ -z "${SHARD:-}" ] && [ -z "${PROJECT:-}" ] \
    || die "leftovers runs after a shard matrix as its own job: set neither shard nor project."
  # Matches the trend merge's `<artifact>-shard-*` download, so it merges in.
  artifact="$artifact-shard-leftover"
fi

# Reports live outside the project so `fermut run` never mutates or scans
# them, and under the workspace so upload-artifact can reach them.
dir=".fermut-action"
mkdir -p "$GITHUB_WORKSPACE/$dir"
out out "$dir"
out out_abs "$GITHUB_WORKSPACE/$dir"
out artifact "$artifact"
# Uploaded with the report, for lib.sh's unflatten.
echo "$artifact" > "$GITHUB_WORKSPACE/$dir/artifact-name"
out wd "$wd"
# Cache-key scope, so projects of one repo don't share a coverage DB.
out scope "${scope:+$scope-}"
suffix="${artifact#"$ARTIFACT"}"
out pooled "$([ -n "$suffix" ] && echo true || echo false)"
out pool "${scope:-root}"
out verdicts_artifact "$ARTIFACT-verdicts$suffix"
