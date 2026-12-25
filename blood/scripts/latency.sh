#!/usr/bin/env bash
# Synthetic prompt-latency bench: PTY byte arrival -> frame present.
#
# Runs the terminal with PHANTTY_TRACE_LATENCY=1 (the app prints one
# `latency_ns=` line per frame that published freshly read PTY bytes) and
# reports count/p50/p95/max in milliseconds.
#
# Usage: blood/scripts/latency.sh [binary] [lines]
set -euo pipefail

BIN="${1:-/tmp/phantty-blood}"
LINES="${2:-120}"
LOG="$(mktemp)"
trap 'rm -f "$LOG"' EXIT
export LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-/home/y0konad/dev/phantty/blood/pkg/ui/linux/third_party/libs}"
export PHANTTY_TRACE_LATENCY=1

# Each line is written as its own PTY chunk with a short gap, mimicking a
# prompt being emitted, so we get one latency sample per chunk.
CMD="i=0; while [ \$i -lt $LINES ]; do printf 'prompt-line-%03d\\n' \$i; i=\$((i+1)); sleep 0.004; done; sleep 2"
timeout 6 "$BIN" -e "$CMD" 2>"$LOG" >/dev/null || true

python3 - "$LOG" <<'EOF'
import sys
vals = []
for line in open(sys.argv[1], errors="replace"):
    line = line.strip()
    if line.startswith("latency_ns="):
        try:
            vals.append(int(line.split("=", 1)[1]) / 1e6)
        except ValueError:
            pass
if not vals:
    print("no samples (trace flag not enabled or no frames)")
    sys.exit(1)
vals.sort()
def pct(p):
    i = min(len(vals) - 1, int(round((p / 100.0) * (len(vals) - 1))))
    return vals[i]
print(f"samples={len(vals)} p50_ms={pct(50):.2f} p95_ms={pct(95):.2f} max_ms={vals[-1]:.2f}")
EOF
