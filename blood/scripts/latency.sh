#!/usr/bin/env bash
# Synthetic prompt-latency bench: PTY byte arrival -> frame present.
#
# Runs the terminal with PHANTTY_TRACE_LATENCY=1 (the app prints one
# `latency_ns=` line per frame that published freshly read PTY bytes) and
# reports count/p50/p95/max in milliseconds.
#
# Usage: blood/scripts/latency.sh [binary] [lines]
set -euo pipefail

BIN="${1:-$HOME/.local/bin/phantty}"
LINES="${2:-120}"
LOG="$(mktemp)"
trap 'rm -f "$LOG"' EXIT
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
export LD_LIBRARY_PATH="${LD_LIBRARY_PATH:+$LD_LIBRARY_PATH:}$ROOT/blood/pkg/ui/linux/third_party/libs"
export PHANTTY_TRACE_LATENCY=1

# Each line is written as its own PTY chunk with a short gap, mimicking a
# prompt being emitted, so we get one latency sample per chunk.
CMD="sleep 0.6; i=0; while [ \$i -lt $LINES ]; do printf 'prompt-line-%03d\\n' \$i; i=\$((i+1)); sleep 0.004; done; sleep 2"
timeout 6 "$BIN" -e "$CMD" 2>"$LOG" >/dev/null || true

python3 - "$LOG" <<'EOF'
import sys
vals = []
stages = {"poll_ns": [], "step_ns": [], "present_ns": []}
for line in open(sys.argv[1], errors="replace"):
    if "latency_ns=" not in line:
        continue
    fields = dict(kv.split("=", 1) for kv in line.split() if "=" in kv)
    try:
        vals.append(int(fields["latency_ns"]) / 1e6)
    except (KeyError, ValueError):
        continue
    for k in stages:
        if k in fields:
            try:
                stages[k].append(int(fields[k]) / 1e6)
            except ValueError:
                pass
if not vals:
    print("no samples (trace flag not enabled or no frames)")
    sys.exit(1)
vals.sort()
def pct(p):
    i = min(len(vals) - 1, int(round((p / 100.0) * (len(vals) - 1))))
    return vals[i]
def avg(xs):
    return sum(xs) / len(xs) if xs else 0.0
print(f"samples={len(vals)} p50_ms={pct(50):.2f} p95_ms={pct(95):.2f} max_ms={vals[-1]:.2f} "
      f"avg_poll_ms={avg(stages['poll_ns']):.2f} avg_step_ms={avg(stages['step_ns']):.2f} avg_present_ms={avg(stages['present_ns']):.2f}")
EOF
