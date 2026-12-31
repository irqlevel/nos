#!/bin/bash
# Keep the release and its manifest in sync. Refuse a stale staging area.
set -euo pipefail
if [[ "${1:-}" == --final ]]; then
    [[ $# == 5 ]] || { echo "expected --final DEST IMAGES LINUX MACOS" >&2; exit 2; }
    shift
    exec python3 "$(dirname "$0")/release-nosctl.py" "$@"
fi
dest=${1:?destination directory}
mkdir "$dest"
cp nos-installer-x86_64.iso nos-x86_64.squashfs nos-arm64.qcow2 "$dest/"
cp nos.qcow2 "$dest/nos-x86_64.qcow2"
cd "$dest"
sha256sum nos-installer-x86_64.iso nos-x86_64.squashfs nos-x86_64.qcow2 nos-arm64.qcow2 >SHA256SUMS
sha256sum -c SHA256SUMS
