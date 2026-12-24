#!/bin/bash
# Usage: measure-macos.sh <exe> <empty profile folder>. Memory, and CPU as a percentage of one core with the window open.
set -euo pipefail
"$1" "$2" "$2/none" &
pid=$!
trap 'kill $pid' EXIT
cpu() { ps -o cputime= -p $pid | awk -F: '{ s = 0; for (i = 1; i <= NF; i++) s = s * 60 + $i; print s }'; }
sleep 20
screencapture -x "$2/../screen.png" || echo "no screen capture"
before=$(cpu)
sleep 40
echo "footprint $(footprint -p $pid | awk -F': ' '/phys_footprint:/ { print $2; exit }')"
echo "cpu $(echo "scale=3; ($(cpu) - $before) * 100 / 40" | bc) %"
cat "$2/log.txt"
