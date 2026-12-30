#!/usr/bin/env bash
# Fail when a fermut subcommand or flag is missing from its reference page.
#
#   scripts/check-cli-docs.sh [path/to/fermut]
#
# Every subcommand needs docs/reference/cli/<cmd>.md, and every long flag
# its `--help` declares must appear on that page. A page that takes another
# command's flags wholesale says so with `<!-- cli-docs: inherits <cmd> -->`,
# and that command's page then counts too. The global -q/-v/--config flags are
# documented once, on docs/reference/cli/index.md; migrate's own --config is
# still checked.
#
# Also fails when a description in run.md's flag tables or configuration.md's key
# table is too long to scan. Link targets don't count toward the length.
set -euo pipefail

fermut=${1:-target/debug/fermut}
docs=docs/reference/cli
status=0

commands=$("$fermut" --help | sed -n '/^Commands:/,/^$/p' | awk 'NR > 1 && NF && $1 != "help" { print $1 }')

for cmd in $commands; do
  page=$docs/$cmd.md
  if [[ ! -f $page ]]; then
    echo "$cmd: no reference page ($page)"
    status=1
    continue
  fi
  pages=("$page")
  for parent in $(sed -n 's/.*<!-- cli-docs: inherits \([a-z-]*\) -->.*/\1/p' "$page"); do
    pages+=("$docs/$parent.md")
  done
  globals='help|quiet|verbose|config'
  [[ $cmd == migrate ]] && globals='help|quiet|verbose'
  # Only flags that start an option line, not ones quoted in help prose.
  flags=$("$fermut" "$cmd" --help \
    | grep -oE '^ +(-[a-zA-Z], )?--[a-z][a-z0-9-]*' \
    | grep -oE -- '--[a-z][a-z0-9-]*' \
    | grep -vxE -- "--($globals)" | sort -u || true)
  missing=()
  for flag in $flags; do
    grep -qE -- "${flag}([^a-z0-9-]|$)" "${pages[@]}" || missing+=("$flag")
  done
  if ((${#missing[@]})); then
    echo "$cmd: undocumented in $page: ${missing[*]}"
    status=1
  fi
done

max_cell=250
for page in "$docs/run.md" docs/reference/configuration.md; do
  long=$(sed -n '/^| `/p' "$page" \
    | sed -E 's/\\\|/\//g; s/\]\([^)]*\)/]/g; s/ +\|$//' \
    | LC_ALL=C awk -F'|' -v max="$max_cell" 'length($NF) > max { split($2, f, "`"); print "  " f[2] " (" length($NF) ")" }')
  if [[ -n $long ]]; then
    echo "$page: descriptions over $max_cell characters; move the detail to a section and link it:"
    echo "$long"
    status=1
  fi
done

if ((status == 0)); then
  echo "all $(wc -w <<<"$commands" | tr -d ' ') subcommands documented"
fi
exit $status
