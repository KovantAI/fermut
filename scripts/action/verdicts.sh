#!/usr/bin/env bash
# Shares one verdict cache across the jobs of a shard matrix. Each shard tests
# a hash-partitioned slice of the mutants, so a per-shard cache only helps that
# same slice next time: a shard-count change, or a shard whose cache was
# evicted, starts cold. Instead every shard uploads its verdicts, the merge (or
# trend) job folds them with `fermut cache merge` into one cache per project,
# and next run every shard restores that.
#
# The pooled cache lives at $GITHUB_WORKSPACE/.fermut-verdicts/<pool>/, with
# <pool> "root" for a single project or "proj-<slug>" for a monorepo project.
#
# verdicts.sh restore   (sweep and the PR gate, before the run)
#   env: POOL, WD          copies <pool>/ into WD/.fermut/
# verdicts.sh stage     (sweep, after the run, even a failed or cancelled one)
#   env: WD, OUT, NAME     copies WD/.fermut/ verdict files to OUT/verdicts/,
#                          NAME (the verdicts artifact) to its artifact-name
# verdicts.sh merge     (merge/trend, after downloading the verdict artifacts)
#   env: FERMUT, OUT, ARTIFACT
#   out: merged=true when a pooled cache was written
source "$(dirname "$0")/lib.sh"

shopt -s nullglob
pooled="$GITHUB_WORKSPACE/.fermut-verdicts"
files=(cache.json cache.journal kill-order.json flaky.json)

case "${1:-}" in
  restore)
    src="$pooled/$POOL"
    if [ ! -f "$src/cache.json" ]; then
      rm -rf "$pooled"
      echo "No pooled verdict cache for $POOL; this run starts cold."
      exit 0
    fi
    mkdir -p "$WD/.fermut"
    for f in "${files[@]}"; do
      if [ -f "$src/$f" ]; then cp "$src/$f" "$WD/.fermut/$f"; fi
    done
    # Out of the tree fermut mirrors and scans.
    rm -rf "$pooled"
    echo "Restored the pooled verdict cache for $POOL."
    ;;
  stage)
    mkdir -p "$OUT/verdicts"
    for f in "${files[@]}"; do
      if [ -f "$WD/.fermut/$f" ]; then cp "$WD/.fermut/$f" "$OUT/verdicts/$f"; fi
    done
    # Only beside verdicts: an artifact of just this file would be noise.
    staged=("$OUT"/verdicts/*)
    if [ "${#staged[@]}" != 0 ]; then echo "$NAME" > "$OUT/verdicts/artifact-name"; fi
    ;;
  merge)
    out merged false
    unflatten "$OUT/verdicts"
    dirs=("$OUT"/verdicts/"$ARTIFACT"-verdicts-*/)
    if [ "${#dirs[@]}" = 0 ]; then
      echo "No shard verdicts to pool."
      exit 0
    fi
    # One "<pool> <order> <path>" line per shard. The leftover wave ran after
    # the shards, so it sorts last: `fermut cache merge` keeps the newest entry
    # of a key in both, but up to 0.11.0 it keeps the last input's.
    lines=()
    for d in "${dirs[@]}"; do
      d="${d%/}"
      [ -f "$d/cache.json" ] || [ -f "$d/cache.journal" ] || continue
      rest="${d##*/}"
      rest="${rest#"$ARTIFACT"-verdicts-}"
      pool=root
      if [[ "$rest" == proj-* ]]; then pool="${rest%%-shard-*}"; fi
      order=0
      if [[ "$rest" == *shard-leftover ]]; then order=1; fi
      lines+=("$pool $order $d/cache.json")
    done
    if [ "${#lines[@]}" = 0 ]; then
      echo "No shard verdicts to pool."
      exit 0
    fi
    sorted="$(printf '%s\n' "${lines[@]}" | sort -k1,1 -k2,2n)"
    for pool in $(printf '%s\n' "$sorted" | cut -d' ' -f1 | uniq); do
      list=()
      while IFS= read -r line; do
        if [ "${line%% *}" = "$pool" ]; then list+=("${line#* * }"); fi
      done <<< "$sorted"
      # An older fermut has no `cache merge`: warn, don't fail the merge job.
      if ! "$FERMUT" cache merge -o "$pooled/$pool/cache.json" "${list[@]}"; then
        echo "::warning title=fermut cache::Could not pool the shard verdict caches for $pool; next run's shards start cold."
        exit 0
      fi
    done
    out merged true
    ;;
  *)
    die "verdicts.sh: expected restore, stage or merge, got \"${1:-}\"."
    ;;
esac
