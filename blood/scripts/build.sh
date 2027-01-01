#!/usr/bin/env bash
# Build phantty (Rust staticlib + Blood app) and install it on this machine.
#
# Requires: blood 0.0.22 (in PATH or ~/.blood/bin), clang 16+ (23 tested) and a
# Rust toolchain (cargo in PATH or ~/.cargo/bin). The stack is one binary: the
# Rust crate in rust/ is linked as a staticlib into the Blood app via FFI.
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
mkdir -p "$(dirname "$OUT")"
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
export PATH="$HOME/.cargo/bin:$HOME/.blood/bin:$PATH"

# Rust component (staticlib) linked into the Blood app through blood/app/package.blood.
CARGO_TARGET_DIR="$ROOT/blood/.blood/rust-target" cargo build --release --offline --manifest-path "$ROOT/rust/Cargo.toml"
mkdir -p "$ROOT/blood/app/.rust"
cp "$ROOT/blood/.blood/rust-target/release/libphantty_rs.a" "$ROOT/blood/app/.rust/libphantty_rs.a"

cd "$ROOT/blood/app"
blood build --opt 3 --lto thin -o "$TMP"
chmod 755 "$TMP"
mv -f "$TMP" "$OUT"
echo "==> installed $OUT"
