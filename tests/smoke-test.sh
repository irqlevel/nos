#!/bin/bash
# Boot smoke test for the x86_64 kernel: build (in Docker), boot headless
# under QEMU TCG with virtio-blk(modern)/virtio-scsi(legacy)/nvme/net/rng
# attached, and assert the serial log reaches the boot-success markers.
#
# Usage: tests/smoke-test.sh [--skip-build]
# Env:   SMOKE_TIMEOUT  seconds to wait for boot markers (default 300)
#        SMOKE_QEMU     qemu binary (default qemu-system-x86_64)
#        SMOKE_CPU      QEMU's -cpu (default QEMU's own, qemu64: SSE2 and no
#                       SSSE3 or AVX, so the crypto crate runs its integer
#                       code); `max` gives TCG's SSSE3, AVX and AVX2
#        SMOKE_LOG      serial log path (default <tmpdir>/nos.log)
#        SMOKE_ISO      the image booted (default nos.iso): `make nos-test.iso
#                       TEST_ISO_ARGS=...` for a parameter nos.iso does not give
#        SMOKE_MACHINE  QEMU's -machine (default QEMU's own, pc)
#        SMOKE_EXTRA    QEMU arguments put before the devices -- an IOMMU has
#                       to be made before the devices behind it
#        SMOKE_MARKER   one more line the serial log must have
#        SMOKE_MIXED_NICS 1: e1000e on eth0 and virtio-net on eth1
#        SMOKE_NUMA     1: two NUMA nodes, CPUs 0-1 and 512 MiB the first's,
#                       CPUs 2-3 and 512 MiB the second's, 21 apart -- QEMU's
#                       SRAT and SLIT; the boot must read them, spread the
#                       free pages over both and pass test_numa
#
# The VT-d boot: `make nos-test.iso TEST_ISO_ARGS=iommu=on`, then
#   SMOKE_ISO=nos-test.iso SMOKE_MACHINE=q35 SMOKE_EXTRA="-device intel-iommu,intremap=on"
#   SMOKE_MARKER="interrupts remapped, the IO-APIC's from" tests/smoke-test.sh --skip-build
# -- the NVMe's DMA through QEMU's unit (virtio's goes around it), and every
# interrupt through its table; with intremap=off and SMOKE_MARKER="passed
# through, queued invalidation", none.
#
# Exit codes: 0 = all markers seen, 1 = panic/timeout/build failure.
set -u
cd "$(dirname "$0")/.."

SKIP_BUILD=0
[ "${1:-}" = "--skip-build" ] && SKIP_BUILD=1

SMOKE_TIMEOUT="${SMOKE_TIMEOUT:-300}"
SMOKE_QEMU="${SMOKE_QEMU:-qemu-system-x86_64}"
CPU_OPTS=()
[ -n "${SMOKE_CPU:-}" ] && CPU_OPTS=(-cpu "$SMOKE_CPU")
SMOKE_ISO="${SMOKE_ISO:-nos.iso}"
MACHINE_OPTS=()
[ -n "${SMOKE_MACHINE:-}" ] && MACHINE_OPTS=(-machine "$SMOKE_MACHINE")
# Word-split on purpose: a list of QEMU arguments
# shellcheck disable=SC2206
EXTRA_OPTS=(${SMOKE_EXTRA:-})
if [ "${SMOKE_MIXED_NICS:-0}" = "1" ]; then
    EXTRA_OPTS+=(-device e1000e,netdev=second -netdev user,id=second)
fi
NUMA_OPTS=()
if [ "${SMOKE_NUMA:-0}" = "1" ]; then
    NUMA_OPTS=(-object memory-backend-ram,id=m0,size=512M -object memory-backend-ram,id=m1,size=512M
               -numa node,nodeid=0,cpus=0-1,memdev=m0 -numa node,nodeid=1,cpus=2-3,memdev=m1
               -numa dist,src=0,dst=1,val=21)
fi

TMPDIR_SMOKE="$(mktemp -d)"
SMOKE_LOG="${SMOKE_LOG:-$TMPDIR_SMOKE/nos.log}"
QEMU_PID=""

cleanup() {
    [ -n "$QEMU_PID" ] && kill "$QEMU_PID" 2>/dev/null
    rm -rf "$TMPDIR_SMOKE"
}
trap cleanup EXIT

fail() {
    echo "SMOKE FAIL: $1"
    if [ -f "$SMOKE_LOG" ]; then
        echo "--- last 30 lines of serial log ---"
        tail -n 30 "$SMOKE_LOG"
    fi
    exit 1
}

if [ "$SKIP_BUILD" = "0" ]; then
    echo "smoke: building (docker, incremental)..."
    docker run --platform linux/amd64 --rm -v "$PWD:/src" -w /src nos-builder \
        bash -c 'make rust && make nocheck' > "$TMPDIR_SMOKE/build.log" 2>&1 \
        || { tail -n 30 "$TMPDIR_SMOKE/build.log"; fail "build failed"; }
fi

[ -f "$SMOKE_ISO" ] || fail "$SMOKE_ISO not found"

# Scratch disks: exercise virtio-blk (modern), virtio-scsi (legacy) and the
# Rust NVMe/MSI-X path on every smoke boot. The virtio-blk one carries an
# ext4 root filesystem, as new installs get one (label nos, 1 KiB blocks so
# the boot-time fstest's files take deeper extent trees and its far file
# more groups), which root=auto mounts on / and fstest=on exercises; ext2's
# roots are ext2-test.py's.
scripts/mkrootfs.sh "$TMPDIR_SMOKE/root.img" 64 "" 1024 > /dev/null \
    || fail "cannot make the root filesystem image"
qemu-img create -q -f qcow2 "$TMPDIR_SMOKE/scsi0.qcow2" 256M
qemu-img create -q -f qcow2 "$TMPDIR_SMOKE/nvme0.qcow2" 256M

echo "smoke: booting (log: $SMOKE_LOG, timeout: ${SMOKE_TIMEOUT}s)..."
"$SMOKE_QEMU" \
    ${CPU_OPTS[@]+"${CPU_OPTS[@]}"} \
    ${MACHINE_OPTS[@]+"${MACHINE_OPTS[@]}"} \
    ${EXTRA_OPTS[@]+"${EXTRA_OPTS[@]}"} \
    ${NUMA_OPTS[@]+"${NUMA_OPTS[@]}"} \
    -display none \
    -m 1G \
    -smp 4 \
    -cdrom "$SMOKE_ISO" \
    -serial "file:$SMOKE_LOG" \
    -drive "file=$TMPDIR_SMOKE/root.img,format=raw,id=drive0,if=none" \
    -device virtio-blk-pci,drive=drive0,disable-legacy=on,disable-modern=off \
    -drive "file=$TMPDIR_SMOKE/scsi0.qcow2,format=qcow2,id=scsi0,if=none" \
    -device virtio-scsi-pci,id=scsi,disable-legacy=off,disable-modern=on \
    -device scsi-hd,drive=scsi0,bus=scsi.0,channel=0,scsi-id=0,lun=0 \
    -drive "file=$TMPDIR_SMOKE/nvme0.qcow2,format=qcow2,id=nvme0,if=none" \
    -device nvme,serial=smoke0,drive=nvme0 \
    -device virtio-net-pci,netdev=net0,disable-legacy=on,disable-modern=off \
    -netdev user,id=net0 \
    -device virtio-rng-pci \
    -device virtio-rng-pci,disable-modern=on,disable-legacy=off \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    &
QEMU_PID=$!

# Success requires all of these, which the kernel prints in this order:
#   "After test"                    - test::test() self-tests passed (early boot, BSP)
#   "Preempt is now on"             - SMP bringup + scheduler alive
#   "test_reap_exited: complete"     - busy BSP reaped exited tasks through softirq
#   "MountRootFs: mounted ext4 on /" - the root image was found and mounted rw
#   "a sparse file past 4 GiB"      - and took a file of it past 2 and 4 GiB,
#                                     holes between its extents
#   "two mounts at once: a call on the other went through"
#                                   - a call on it went through while one on a
#                                     mount of fstest's own was held, and a
#                                     second there waited: a lock a mount
#   "fstest: passed"                - the filesystem self-test ran on it
#   "boot: complete"                - shells started, kernel reached the idle loop
MARKERS=("After test" "Preempt is now on" "test_reap_exited: complete" "MountRootFs: mounted ext4 on /" "a sparse file past 4 GiB"
         "two mounts at once: a call on the other went through" "fstest: passed"
         "EntropySource registered: rng0" "EntropySource registered: rng1" "boot: complete")
[ -n "${SMOKE_MARKER:-}" ] && MARKERS+=("$SMOKE_MARKER")
MARKERS+=("net frame selftest: passed")
if [ "${SMOKE_MIXED_NICS:-0}" = "1" ]; then
    MARKERS+=("e1000e: eth0 ready" "virtio-net: eth1 is up")
fi
# Two nodes: both read from the tables, the free pages on both, and the
# allocator's self-test held to them
[ "${SMOKE_NUMA:-0}" = "1" ] && MARKERS+=("numa: node 1 (domain 1): CPUs 2-3 (2)" "mm: node 1: "
                                          "test_numa: 2 nodes")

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
        echo "smoke: OK (${ELAPSED}s)"
        exit 0
    fi
done

fail "timeout after ${SMOKE_TIMEOUT}s waiting for: ${MARKERS[*]}"
