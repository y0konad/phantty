#!/usr/bin/env bash
# Build phantty (Blood) and install it on this machine.
#
# Requires: blood 0.0.22 (in PATH or ~/.blood/bin) and clang 16+ (23 tested).
# The vendored packages live under blood/pkg (copied from the official Blood
# release, with local patches) and the wgpu-native headers/libs are in
# blood/pkg/ui/linux/third_party.
#
# Why the wrapper: Blood passes -fno-gnu-inline-asm to C sources, but pkg/ui's
# ui_linux.h emits a GNU .deplibs asm record. The wrapper drops that flag.
#
# Usage: blood/scripts/build.sh [OUT]   (default: ~/.local/bin/phantty)
# The binary is built into a temp file next to OUT and moved into place, so it
# can replace a running phantty without ETXTBSY.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${1:-$HOME/.local/bin/phantty}"
TMP="$(mktemp "$(dirname "$OUT")/.phantty-build.XXXXXX")"
trap 'rm -f "$TMP"' EXIT

WRAP="$(mktemp)"
trap 'rm -f "$WRAP" "$TMP"' EXIT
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
blood build --opt 3 --lto thin -o "$TMP"
mkdir -p "$(dirname "$OUT")"
chmod 755 "$TMP"
mv -f "$TMP" "$OUT"
echo "==> installed $OUT"
