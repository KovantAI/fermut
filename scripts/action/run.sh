#!/usr/bin/env bash
# Runs `fermut run`. Records the exit code instead of failing, so the report is
# always published; gate.sh decides the job's fate. A run that writes no report
# is a setup failure and fails here.
#
# env: FERMUT, PY, SOURCE, TESTS, OUT
#      DIFF_BASE   diff-scope to this base; empty runs the whole tree
#      SHARD       optional "i/n"; a shard never gates
#      MUTANTS_FROM optional merged report: a leftover wave, never gates
#      FAIL_UNDER  optional threshold
#      EXTRA_ARGS  word-split extra flags
#      VERIFY_BASELINE "true" runs the unmutated baseline first, which sizes
#                  per-mutant timeouts from it; anything else skips it
# out: rc
source "$(dirname "$0")/lib.sh"

args=(--no-history
      --json "$OUT/report.json" --markdown "$OUT/report.md")
# `--no-coverage` in args conflicts with `--coverage`; let the caller's win.
case " $EXTRA_ARGS " in
  *" --no-coverage "*) ;;
  *) args+=(--coverage .coverage) ;;
esac
# History is off above, so the baseline's only job here is sizing timeouts
# (and failing fast on a red suite); `--timeout-factor` needs it.
# Off by default: the budget is capped by `--timeout` (30 s), so it only
# helps a suite under ~8 s, and a long suite would pay a full extra run (or
# hit `--baseline-timeout`) for nothing.
if [ "${VERIFY_BASELINE:-false}" != "true" ]; then args+=(--no-verify-baseline); fi
if [ -n "$SOURCE" ]; then args=("$SOURCE" "${args[@]}"); fi
if [ -n "$PY" ]; then args+=(--python "$PY"); fi
if [ -n "$TESTS" ]; then args+=(--tests "$TESTS"); fi
if [ -n "$DIFF_BASE" ]; then
  args+=(--diff-only "$DIFF_BASE")
else
  args+=(--no-diff-only)
fi
if [ -n "$SHARD" ]; then
  # A shard sees one slice of the universe; its score gates nothing.
  args+=(--shard "$SHARD" --no-fail)
elif [ -n "${MUTANTS_FROM:-}" ]; then
  args+=(--mutants-from "$MUTANTS_FROM" --no-fail)
elif [ -n "$FAIL_UNDER" ]; then
  args+=(--fail-under "$FAIL_UNDER")
fi

set +e
# shellcheck disable=SC2086 # EXTRA_ARGS is word-split on purpose.
"$FERMUT" run "${args[@]}" $EXTRA_ARGS
rc=$?
set -e

out rc "$rc"
if [ ! -s "$OUT/report.json" ]; then
  die "fermut exited $rc without writing a report — a setup failure, not a mutation result. See the log above."
fi
