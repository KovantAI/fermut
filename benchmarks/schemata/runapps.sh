#!/usr/bin/env bash
# ref vs --schemata parity on app suites copied to APPS,
# each with its own venv at $VENVS/<app>/.venv (default ~/code). Usage: RUN=n runapps.sh [app...]
# The apps live in runapps.local.sh (gitignored), which sets DEFAULT_APPS="app-a app-b" and
# app_config() { case $1 in app-a) sample=0.04; extra=(--pytest-arg=...) ;; ... esac; }
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT:-$HERE/results/10repo}
VENVS=${VENVS:-$HOME/code}
FERMUT=${FERMUT:-$HERE/../../target/release/fermut}
APPS=${APPS:?set APPS to the directory holding the app copies}
UNIT="not integration and not acceptance and not manual and not redteam and not agentdojo and not bdd and not azure"
. "$HERE/runapps.local.sh" || exit 1
mkdir -p "$OUT"
for app in ${*:-$DEFAULT_APPS}; do
  app_config "$app"
  for mode in ${MODES:-ref schemata}; do
    flag=(--no-schemata); [ "$mode" = schemata ] && flag=(--schemata)  # on by default
    t0=$(date +%s)
    ( cd "$APPS/$app" && PATH="$VENVS/$app/.venv/bin:$PATH" ${MEASURE:+python3 "$HERE/peakrss.py" "$OUT/$mode-$app${RUN:+-r$RUN}.rss.json" --} "$FERMUT" run src --tests tests \
        --coverage "$APPS/$app/.coverage" --no-cache --no-history --timeout 30 --baseline-timeout 1800 ${JOBS:+--jobs $JOBS} \
        --sample "$sample" --pytest-arg=-m "--pytest-arg=$UNIT" ${extra[@]+"${extra[@]}"} \
        --json "$OUT/$mode-$app${RUN:+-r$RUN}.json" ${flag[@]+"${flag[@]}"} ) > "$OUT/$mode-$app${RUN:+-r$RUN}.log" 2>&1
    echo "$app $mode${RUN:+ r$RUN} rc=$? wall=$(( $(date +%s) - t0 ))s" | tee -a "$OUT/walls.txt"
  done
done
