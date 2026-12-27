#!/usr/bin/env bash
# Reproducible sanitized release build & OpenWrt packaging script (Linux / macOS)
set -euo pipefail

VERSION="${1:-0.1.0}"
TARGET="${2:-x86_64-unknown-linux-musl}"
ARCH="${3:-x86_64}"
OPKG_ARCH="${4:-x86_64}"

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

mkdir -p dist

RUSTFLAGS="--remap-path-prefix=${HOME}=/build --remap-path-prefix=${REPO_ROOT}=/src -C target-feature=+crt-static" \
  cargo build --release --target "$TARGET"

cp "target/${TARGET}/release/quietfm" "dist/quietfm"
./scripts/sanitize-check.sh "dist/quietfm"
python3 ./scripts/package-openwrt.py \
  --binary "dist/quietfm" \
  --version "$VERSION" \
  --arch "$ARCH" \
  --opkg-arch "$OPKG_ARCH" \
  --out-dir "dist"
rm -f "dist/quietfm"

echo "Release artifacts ready in dist/"
