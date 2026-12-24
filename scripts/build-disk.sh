#!/bin/bash
# Build a bootable MBR disk image: GRUB in the boot sector, one ext4
# partition labelled "nos" holding /boot/kernel64.elf, /boot/grub and the
# root filesystem the kernel mounts read-write at boot (root=auto finds it
# by the label). Everything runs inside Docker, and nothing needs root:
# mke2fs populates the filesystem from a directory (-d) and writes it at an
# offset inside the image (-E offset=), GRUB's boot code is dd'ed in.
#
# Usage from host: scripts/build-disk.sh
#   SIZE_MB   image size (default 1024)
#   ROOTFS    a directory whose content goes into the root filesystem next
#             to /boot (optional; e.g. modules under lib/modules)
set -e

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"

# The commit the kernel says it is (`version`): worked out here, since the
# builder image has no git, as scripts/build-iso-docker.sh does
if [ -z "${GIT_DESC:-}" ]; then
    GIT_DESC="$(git -C "$PROJECT_ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)"
    if git -C "$PROJECT_ROOT" status --porcelain -uno 2>/dev/null | grep -q .; then
        GIT_DESC="$GIT_DESC-dirty"
    fi
fi

# Step 1: Build kernel inside Docker
docker build --platform linux/amd64 -t nos-builder "$PROJECT_ROOT"
docker run --platform linux/amd64 --rm -e "VERSION=${VERSION:-dev}" -e "GIT_DESC=$GIT_DESC" -v "$PROJECT_ROOT:/src" -w /src nos-builder bash -c 'make clean && make nocheck'

# Step 2: Build the disk image inside Docker
ROOTFS_MOUNT=""
if [ -n "${ROOTFS:-}" ]; then
    ROOTFS_ABS="$(cd "$ROOTFS" && pwd)"
    ROOTFS_MOUNT="-v $ROOTFS_ABS:/rootfs:ro"
fi

docker run --platform linux/amd64 --rm \
    -e "SIZE_MB=${SIZE_MB:-1024}" \
    -v "$PROJECT_ROOT:/src" $ROOTFS_MOUNT -w /src nos-builder \
    bash scripts/vm-disk.sh x86_64
