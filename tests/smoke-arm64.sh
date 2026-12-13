#!/bin/bash
# Boot smoke test for the arm64 kernel: build (in Docker), boot QEMU virt
# headless with virtio-mmio blk/net/rng attached, and assert the serial log
# reaches the boot-success markers. Uses TCG by default so it runs anywhere
# (CI included); set SMOKE_HVF=1 on Apple Silicon for the accelerated run.
#
# Usage: tests/smoke-arm64.sh [--skip-build]
# Env:   SMOKE_TIMEOUT  seconds to wait for boot markers (default 300)
#        SMOKE_HVF      set to 1 to use -accel hvf -cpu host
#        SMOKE_LOG      serial log path (default <tmpdir>/nos-arm64.log)
#        SMOKE_LOW_MMIO 1: a low PCI window only, NVMe and hugepages=60%
set -u
cd "$(dirname "$0")/.."

SKIP_BUILD=0
[ "${1:-}" = "--skip-build" ] && SKIP_BUILD=1

SMOKE_TIMEOUT="${SMOKE_TIMEOUT:-300}"

ACCEL_OPTS="-accel tcg -cpu cortex-a72"
[ "${SMOKE_HVF:-0}" = "1" ] && ACCEL_OPTS="-accel hvf -cpu host"

TMPDIR_SMOKE="$(mktemp -d)"
SMOKE_LOG="${SMOKE_LOG:-$TMPDIR_SMOKE/nos-arm64.log}"
QEMU_PID=""

cleanup() {
    [ -n "$QEMU_PID" ] && kill "$QEMU_PID" 2>/dev/null
    rm -rf "$TMPDIR_SMOKE"
}
trap cleanup EXIT

fail() {
    echo "SMOKE-ARM64 FAIL: $1"
    if [ -f "$SMOKE_LOG" ]; then
        echo "--- last 30 lines of serial log ---"
        tail -n 30 "$SMOKE_LOG"
    fi
    exit 1
}

if [ "$SKIP_BUILD" = "0" ]; then
    echo "smoke-arm64: building (docker, incremental)..."
    docker run --platform linux/amd64 --rm -v "$PWD:/src" -w /src nos-builder \
        bash -c 'make nocheck ARCH=aarch64' > "$TMPDIR_SMOKE/build.log" 2>&1 \
        || { tail -n 30 "$TMPDIR_SMOKE/build.log"; fail "build failed"; }
fi

[ -f nos-arm64.img ] || fail "nos-arm64.img not found"

# The virtio-blk disk carries an ext4 root filesystem, as new installs get
# one (label nos, 1 KiB blocks, so that fstest's files take deeper extent
# trees), that root=auto mounts on / and fstest=on exercises; ext2's roots
# are ext2-test.py's.
scripts/mkrootfs.sh "$TMPDIR_SMOKE/root.img" 64 "" 1024 > /dev/null \
    || fail "cannot make the root filesystem image"

# hugepages=64M: the huge pool reserved at boot, and a block of it handed
# out, written and given back by the frames' selftest -- on every arm64
# boot, here and in CI's UB-sanitized one. x86's nos.iso boots without one:
# the hv gates that boot it give their guests 4 KiB frames.
MACHINE=virt,gic-version=3
HUGE=64M
PCI=()
if [ "${SMOKE_LOW_MMIO:-0}" = "1" ]; then
    # The NVMe has a 64-bit BAR and only the low window to put it in.
    # Leave less RAM than the old DMA VA layout needed for its largest class.
    MACHINE="$MACHINE,highmem=off"
    HUGE=60%
    qemu-img create -q -f raw "$TMPDIR_SMOKE/nvme.img" 64M || fail "cannot make the NVMe disk"
    PCI=(-drive "file=$TMPDIR_SMOKE/nvme.img,format=raw,id=nvme,if=none" -device nvme,drive=nvme,serial=smoke)
fi

echo "smoke-arm64: booting (log: $SMOKE_LOG, timeout: ${SMOKE_TIMEOUT}s)..."
qemu-system-aarch64 \
    -M "$MACHINE" \
    ${PCI[@]+"${PCI[@]}"} \
    -smp 4 \
    -m 1024 \
    $ACCEL_OPTS \
    -kernel nos-arm64.img \
    -append "root=auto fstest=on hugepages=$HUGE" \
    -global virtio-mmio.force-legacy=false \
    -drive "file=$TMPDIR_SMOKE/root.img,format=raw,id=hd,if=none" \
    -device virtio-blk-device,drive=hd \
    -device virtio-net-device,netdev=net0 -netdev user,id=net0 \
    -device virtio-rng-device \
    -serial "file:$SMOKE_LOG" \
    -display none \
    &
QEMU_PID=$!

# Printed in this order on a healthy boot:
#   "Self test passed"                - test::test() green (mm/lib self-tests)
#   "Cpus started"                    - every DTB CPU came up via PSCI CPU_ON
#   "After test"                      - multitasking test green with SMP on
#   "test_reap_exited: complete"     - busy BSP reaped exited tasks through softirq
#   "MountRootFs: mounted ext4 on /"  - the root image was found and mounted rw
#   "a sparse file past 4 GiB"        - and took a file of it past 2 and 4 GiB,
#                                       holes between its extents
#   "two mounts at once: a call on the other went through"
#                                     - a call on it went through while one on
#                                       a mount of fstest's own was held, and a
#                                       second there waited: a lock a mount
#   "fstest: passed"                  - the filesystem self-test ran on it
#   "boot: complete"                  - shell started, BSP reached the idle loop
MARKERS=("Self test passed" "Cpus started" "After test" "test_reap_exited: complete" "MountRootFs: mounted ext4 on /"
         "a sparse file past 4 GiB" "two mounts at once: a call on the other went through" "fstest: passed"
         "EntropySource registered: rng0" "boot: complete")

if [ "${SMOKE_LOW_MMIO:-0}" = "1" ]; then
    MARKERS+=("block: nvme0 registered" "307 2MiB blocks reserved")
fi

ELAPSED=0
while [ "$ELAPSED" -lt "$SMOKE_TIMEOUT" ]; do
    sleep 2
    ELAPSED=$((ELAPSED + 2))

    kill -0 "$QEMU_PID" 2>/dev/null || { QEMU_PID=""; fail "qemu exited prematurely"; }
    [ -f "$SMOKE_LOG" ] || continue

    if grep -q "PANIC:" "$SMOKE_LOG"; then
        fail "kernel panic"
    fi
    if grep -q "fstest: FAILED" "$SMOKE_LOG"; then
        fail "filesystem self-test failed"
    fi
    # A source that registered and then gave nothing: the virtio-rng driver
    # probed its device but its queue is not working
    if grep -q "reseeded from 0 of" "$SMOKE_LOG"; then
        fail "an entropy source registered but gave nothing"
    fi

    DONE=1
    for m in "${MARKERS[@]}"; do
        grep -q "$m" "$SMOKE_LOG" || { DONE=0; break; }
    done
    if [ "$DONE" = "1" ]; then
        echo "smoke-arm64: OK (${ELAPSED}s)"
        exit 0
    fi
done

fail "timeout after ${SMOKE_TIMEOUT}s waiting for: ${MARKERS[*]}"
