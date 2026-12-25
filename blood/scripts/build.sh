#!/usr/bin/env bash
# Build phantty (Blood) on Arch Linux.
#
# Requires: blood 0.0.22 (in PATH or ~/.blood/bin) and clang 16+ (23 tested).
# The vendored packages live under blood/pkg (copied from the official Blood
# release) and the wgpu-native headers/libs are in blood/pkg/ui/linux/third_party.
#
# Why the wrapper: Blood passes -fno-gnu-inline-asm to C sources, but pkg/ui's
# ui_linux.h emits a GNU .deplibs asm record. The wrapper drops that flag.
#
# Usage: blood/scripts/build.sh [OUT]   (default: /tmp/phantty-blood)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${1:-/tmp/phantty-blood}"

WRAP="$(mktemp)"
trap 'rm -f "$WRAP"' EXIT
cat > "$WRAP" <<'EOF'
#!/bin/bash
filtered=()
for a in "$@"; do
  [ "$a" = "-fno-gnu-inline-asm" ] || filtered+=("$a")
done
exec /usr/bin/clang "${filtered[@]}"
EOF
chmod +x "$WRAP"

export BLOOD_CC="$WRAP"
export PATH="$HOME/.blood/bin:$PATH"
cd "$ROOT/blood/app"
blood build --opt 3 --lto thin -o "$OUT"
echo "==> $OUT"
echo "run with: LD_LIBRARY_PATH=$ROOT/blood/pkg/ui/linux/third_party/libs"
