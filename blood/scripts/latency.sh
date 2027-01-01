#!/usr/bin/env bash
# Synthetic prompt-latency bench: PTY read -> frame present.
#
# Waits longer than the worst warm startup before writing so the samples are not the
# accumulated first frame; keeps samples in order and drops the first 10 as warmup.
# Run twice with different gaps: 20 ms lines measure latency, 4 ms lines measure frame
# merging (samples < lines there is expected).
#
# Usage: blood/scripts/latency.sh [binary] [lines] [gap_ms]
#   latency.sh ~/.local/bin/phantty 200 20
#   latency.sh ~/.local/bin/phantty 1000 4
set -euo pipefail

BIN="${1:-$HOME/.local/bin/phantty}"
LINES="${2:-200}"
GAP_MS="${3:-20}"
GAP_S="$(python3 -c 'import sys; print(int(sys.argv[1]) / 1000.0)' "$GAP_MS")"
LOG="$(mktemp)"
trap 'rm -f "$LOG"' EXIT
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
export LD_LIBRARY_PATH="${LD_LIBRARY_PATH:+$LD_LIBRARY_PATH:}$ROOT/blood/pkg/ui/linux/third_party/libs"
export PHANTTY_TRACE_LATENCY=1

# Lead sleep: 1.5 s covers warm startup (~0.4-0.9 s) before the first measured line.
LEAD="sleep 1.5"
CMD="$LEAD; i=0; while [ \$i -lt $LINES ]; do printf 'prompt-line-%03d\\n' \$i; i=\$((i+1)); sleep $GAP_S; done; sleep 1"
LIMIT=$((10 + (LINES * GAP_MS) / 1000 + 4))
rc=0
timeout "$LIMIT" "$BIN" -e "$CMD" 2>"$LOG" >/dev/null || rc=$?

export LAT_EXIT="$rc"
python3 - "$LOG" "$GAP_MS" <<'EOF'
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
raw = len(vals)
vals = vals[10:]  # warmup
for k in stages:
    if len(stages[k]) > 10:
        stages[k] = stages[k][10:]
if not vals:
    print("no samples (trace flag not enabled or no frames)")
    sys.exit(1)
vals.sort()
def pct(p):
    i = min(len(vals) - 1, int(round((p / 100.0) * (len(vals) - 1))))
    return vals[i]
def avg(xs):
    return sum(xs) / len(xs) if xs else 0.0
load = open("/proc/loadavg").read().split()[:3]
exit_code = __import__("os").environ.get("LAT_EXIT", "0")
print(f"samples={len(vals)}/{raw} gap_ms={sys.argv[2]} p50_ms={pct(50):.2f} p95_ms={pct(95):.2f} max_ms={vals[-1]:.2f} "
      f"avg_poll_ms={avg(stages['poll_ns']):.2f} avg_step_ms={avg(stages['step_ns']):.2f} "
      f"avg_present_ms={avg(stages['present_ns']):.2f} exit={exit_code} load={'/'.join(load)}")
if exit_code not in ("0", "124"):
    print(f"warning: terminal exited with status {exit_code}", file=sys.stderr)
EOF
