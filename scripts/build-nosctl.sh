#!/bin/bash
# Build the release payloads for one OS. Run on macOS for Universal 2.
set -euo pipefail
platform=${1:?expected linux or macos}
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root/tools/nosctl"
export NOSCTL_VERSION=${VERSION:-dev}
export NOSCTL_REVISION=${GITHUB_SHA:-$(git rev-parse HEAD)}
export CARGO_TARGET_DIR="$root/out/nosctl"
dest="$root/out/nosctl-$platform"
mkdir -p "$dest"
build() {
    cargo build --offline --locked --release --target "$1" --target "$2"
}
case "$platform" in
    linux)
        build x86_64-unknown-linux-musl aarch64-unknown-linux-musl
        cp "$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/nosctl" "$dest/nosctl-linux-x86_64"
        cp "$CARGO_TARGET_DIR/aarch64-unknown-linux-musl/release/nosctl" "$dest/nosctl-linux-arm64"
        ;;
    macos)
        export MACOSX_DEPLOYMENT_TARGET=11.0
        build x86_64-apple-darwin aarch64-apple-darwin
        bin="$dest/nosctl-macos-universal"
        lipo -create "$CARGO_TARGET_DIR/"{aarch64,x86_64}-apple-darwin/release/nosctl -output "$bin"
        codesign --force --sign - "$bin"
        codesign --verify --strict --all-architectures "$bin"
        lipo "$bin" -verify_arch x86_64 arm64
        for cpu in x86_64 arm64; do
            otool -arch "$cpu" -L "$bin" | awk 'NR > 1 && $1 !~ "^/(usr/lib|System/Library)/" {print; exit 1}'
            arch "-$cpu" "$bin" version --client
        done
        ;;
    *) echo "expected linux or macos" >&2; exit 2 ;;
esac
cd "$dest"
shasum -a 256 nosctl-* >SHA256SUMS
shasum -a 256 -c SHA256SUMS
