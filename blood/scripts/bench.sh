#!/usr/bin/env bash
# Idle CPU/RSS probe for a terminal binary (T2 measurement harness).
#
# Usage:
#   blood/scripts/bench.sh <label> <binary> [args...]
# Example:
#   blood/scripts/bench.sh blood ~/.local/bin/phantty -e "sleep 30"
#   blood/scripts/bench.sh rust  /ruta/a/phantty-rust -e 'sleep 30'   # build del tag v0.1.0-rust
#
# Prints: label, alive, CPU jiffies over the sample window, RSS (kB).
set -euo pipefail

if [ $# -lt 2 ]; then
  echo "usage: $0 <label> <binary> [args...]" >&2
  exit 2
fi

LABEL="$1"; shift
BIN="$1"; shift
SAMPLE_SECS="${BENCH_SAMPLE_SECS:-3}"
WARMUP_SECS="${BENCH_WARMUP_SECS:-2}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
export LD_LIBRARY_PATH="${LD_LIBRARY_PATH:+$LD_LIBRARY_PATH:}$ROOT/blood/pkg/ui/linux/third_party/libs"

"$BIN" "$@" >/tmp/bench-"$LABEL".log 2>&1 &
PID=$!
sleep "$WARMUP_SECS"
if [ ! -d /proc/$PID ]; then
  echo "$LABEL: exited before sample (see /tmp/bench-$LABEL.log)" >&2
  exit 1
fi
A=$(awk '{print $14+$15}' /proc/$PID/stat)
sleep "$SAMPLE_SECS"
B=$(awk '{print $14+$15}' /proc/$PID/stat 2>/dev/null || echo "$A")
RSS=$(awk '/VmRSS/{print $2}' /proc/$PID/status 2>/dev/null || echo 0)
echo "$LABEL: alive=$([ -d /proc/$PID ] && echo yes || echo no) cpu_jiffies_${SAMPLE_SECS}s=$((B-A)) rss_kb=$RSS"
kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true
