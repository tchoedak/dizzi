#!/usr/bin/env bash
# Builds a static Linux `dizzi` (musl), the same binary a release's
# `dizzi-<arch>-unknown-linux-musl.tar.gz` carries (built by dist, see
# dist-workspace.toml), and what the benchmark adapter uploads with
# `--ak binary_dir=target/linux` to test changes not yet released.
# Usage: benchmarks/build-linux.sh [arm64|amd64]
# Output: target/linux/<arch>/dizzi
set -euo pipefail
arch="${1:-$(uname -m | sed 's/x86_64/amd64/; s/aarch64/arm64/')}"
case "$arch" in arm64|amd64) ;; *) echo "arch must be arm64 or amd64, not $arch" >&2; exit 2;; esac
root="$(cd "$(dirname "$0")/.." && pwd)"
docker run --rm --platform "linux/$arch" \
  -v "$root":/src -w /src \
  -v dizzi-cargo-registry:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR="/src/target/linux/$arch/build" \
  rust:1-alpine sh -euc '
    apk add --no-cache musl-dev >/dev/null
    cargo build --release --locked -p dizzi
    cp "$CARGO_TARGET_DIR/release/dizzi" "/src/target/linux/'"$arch"'/dizzi"
  '
file "$root/target/linux/$arch/dizzi" 2>/dev/null || true
echo "$root/target/linux/$arch/dizzi"
