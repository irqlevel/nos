#!/bin/bash
# In nos-builder after make nocheck for both architectures. One release
# download holds the installable system and the per-architecture files.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${VERSION:?release tag}" "${PANEL_BUNDLE:?panel tarball}" "${PANEL_BUNDLE_URL:?release image URL}"
[[ "$VERSION" =~ ^v[0-9][0-9a-zA-Z.+_-]*$ ]]
[[ "$PANEL_BUNDLE_URL" == */nos-x86_64.squashfs ]]
extra=$(mktemp -d)
trap 'rm -rf "$extra"' EXIT
mkdir -p "$extra/arm64/lib/modules" "$extra/arm64/boot"
cp bin/kernel64.elf "$extra/kernel-x86_64.elf"
cp bin/kernel-arm64.elf "$extra/arm64/kernel-arm64.elf"
cp nos-arm64.img "$extra/arm64/boot/"
cp out/aarch64/modules/*.ko "$extra/arm64/lib/modules/"
cp "$PANEL_BUNDLE" "$extra/panel.tar.gz"
sed "s|^NOS_RELEASE=@NOS_RELEASE@\$|NOS_RELEASE=$VERSION|" scripts/installer/install.sh > "$extra/install.sh"
grep -Fxq "NOS_RELEASE=$VERSION" "$extra/install.sh"
chmod 0755 "$extra/install.sh"
make image RELEASE_FILES="$extra"
bash scripts/vm-disk.sh aarch64
