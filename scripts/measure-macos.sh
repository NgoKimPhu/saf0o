#!/bin/bash
# Usage: measure-macos.sh <seconds> <exe>...  Same three states as measure.ps1. CPU is a percentage of one core.
set -euo pipefail
seconds=$1; shift
rows=()
trap 'for r in "${rows[@]}"; do kill "${r%% *}" 2>/dev/null || true; done' EXIT
cpu() { ps -o cputime= -p "$1" | awk -F: '{ s = 0; for (i = 1; i <= NF; i++) s = s * 60 + $i; print s }'; }
for exe in "$@"; do
  for state in accounts review hidden; do
    hidden=(); [ "$state" = hidden ] && hidden=(SPIKE_HIDDEN=1)
    env SPIKE_PAGE=$state ${hidden[@]+"${hidden[@]}"} "$exe" &
    rows+=("$! $(basename "$exe") $state")
  done
done
sleep 15
screencapture -x screen.png || echo "no screen capture"
before=(); for r in "${rows[@]}"; do before+=("$(cpu "${r%% *}")"); done
sleep "$seconds"
printf '%-10s %-9s %-14s %s\n' exe state footprint cpu%
for i in "${!rows[@]}"; do
  read -r pid name state <<<"${rows[$i]}"
  after=$(cpu "$pid")
  foot=$(footprint -p "$pid" | awk -F': ' '/phys_footprint:/ { print $2; exit }')
  [ -n "$foot" ] || { echo "no footprint for $name $state"; exit 1; }
  printf '%-10s %-9s %-14s %s\n' "$name" "$state" "$foot" "$(echo "scale=3; ($after - ${before[$i]}) * 100 / $seconds" | bc)"
done
