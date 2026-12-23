# Local RAID for a bootable nos host

The first target was a server with two disks. Either disk of a mirror
should boot the server after a clean stop. After a disk fails, a write on
the survivor must still be there when the old disk returns. The same
block layer now also handles a striped root, where losing either disk
loses the array.

See [installation and recovery](../docs/install.md#two-disks-for-the-system)
for operator instructions and [the gates](../docs/testing.md#bootable-raid-arrays)
for reproducing the QEMU tests.

## Choices

Linux already installs and maintains the system image. Use Linux MD 1.2
so rescue Linux can mount the same root, check it and rebuild a mirror.
Limit the writer to the two-disk profile made by the installer. Compare
the [on-disk fields](https://github.com/torvalds/linux/blob/master/include/uapi/linux/raid/md_p.h)
and [Linux transitions](https://github.com/torvalds/linux/blob/master/drivers/md/md.c)
with devices created by [mdadm](https://man7.org/linux/man-pages/man8/mdadm.8.html)
whenever extending the profile.

The [AX41 boot loop](../docs/real-hardware.md#hetzner-ax41-1-ltd-dedicated-server)
came from a one-shot flag GRUB could not clear on an MD mirror.
[GRUB limits where it saves its environment](https://www.gnu.org/software/grub/manual/grub/grub.pdf#page=80).
Give each disk a local, self-contained boot tree. Keep the single-disk
trial mechanism off on arrays. Invalidate the root generation before
changing system files and publish it after both boot trees. On an
interrupted update allow the saved generation only read-only.
Reject every other mismatch.

## Implementation sequence

1. **Identify the array.** The [MD codec](../src/crates/common/storage/mdraid/src/lib.rs)
   checks the checksum, role table, geometry, feature flags, membership and
   recovery state. A device number indexes the roles and may change after
   replacement. Enumeration order never chooses a source. The installer
   pins the level, array UUID, ext4 UUID and boot generation.
2. **Serve the mirror.** The [block driver](../src/crates/layers/block/src/raid.rs)
   serializes changes under one sleeping mutex. Read from alternating
   roles, issue both writes before waiting where the driver allows,
   and bound asynchronous member I/O using owned DMA buffers.
   Persist dirty state before the first write, fence a failed member on
   the survivor, and flush before marking clean after VFS unmount. An
   event count alone cannot identify the authoritative copy. Dirty
   mirrors need a full comparison. A dirty singleton needs rescue.
3. **Serve the stripe.** Reuse the same discovery, claims, root selection,
   status and installer. Require both roles and equal usable size. Linux
   stores zero in the RAID0 component size field on the tested profile,
   so derive the capacity from the two data areas. Split requests at
   chunk boundaries and stop the array on any I/O failure.
4. **Install and maintain.** Preview both disks before writing either.
   Create the array once and populate ext4 once. Keep maintenance on the
   assembled device in Linux. Rebuild a replacement through Linux MD and
   install GRUB on it before returning to service.
5. **Recover online.** Each array owns a bounded queue and a worker.
   A background job compares or rebuilds a page under the same mutex
   as foreground writes. Only the authoritative member serves reads
   during recovery. Use the MD recovery offset on the copy, and trust
   it only when the events match and both members stopped cleanly.
   A clean survivor can start alone unless `raidstrict=on` was set.
6. **Keep arrays separate.** Reserve md0 for the root and md1 through
   md7 for explicitly requested UUIDs. Include both boot and data
   volumes in the installer. Recovery of an entire boot disk also
   requires GRUB and the ESP, handled by `nos-install replace`.
7. **Queue independent mirror I/O.** The [worker](../src/crates/layers/block/src/raid/worker.rs)
   accepts up to 64 pending requests. It takes up to 16 reads or disjoint
   writes in FIFO order. A direction change, overlapping write, flush or
   FUA ends the batch. The [batch](../src/crates/layers/block/src/raid/batch.rs)
   submits reads to alternating members and writes to both before waiting.
   Wait for every accepted command and persist any exclusion before
   acknowledging writes. Scrub, rebuild and synchronous members use the
   ordered path. Contiguous transfers can reach 64 KiB on capable disks.
   Merge adjacent filesystem pages up to this limit when both their
   sectors and their bytes in the batch buffer are contiguous.

The [DMA window](../src/crates/layers/block/src/queue/window.rs) has one
buffer and two completion tags per slot. Allocate it once on first use
(up to 1 MiB per mirror). If allocation fails, continue serially. Full
buffers of the mirror's device queue move to the worker. Both controllers
read the same allocation on writes. Short requests and fixed-address
callers use a private buffer per request. A timed-out DMA keeps its old
pages and completion tag. Return the slot's spare to the caller, retry
reads on the survivor, and switch to serial transfers. Device queue
completions now carry the current address, so rebuild modules with the
kernel. The MD format stays the same.

## RAID1 measurements

The [AHCI benchmark](../docs/testing.md#measuring-raid1-overhead) compared
`ee2efdf4` with the batched implementation under QEMU TCG. Two boots per
build, four rounds per boot, gave eight paired measurements per workload.
The speedup is the ratio of median RAID1 IOPS. The last two columns give
the median throughput loss against the single disk paired with each run.
All rows use asynchronous I/O before the final flush.

| Workload | Depth | Old IOPS | New IOPS | Speedup | Old loss | New loss |
|---|---:|---:|---:|---:|---:|---:|
| Random read, 4 KiB | 8 | 15,407 | 48,184 | 3.13× | 83.7% | 48.9% |
| Random write, 4 KiB | 8 | 13,859 | 33,247 | 2.40× | 84.7% | 60.0% |
| Sequential read, 32 KiB | 8 | 2,124 | 44,258 | 20.84× | 97.8% | 50.1% |
| Sequential write, 32 KiB | 8 | 1,861 | 32,958 | 17.71× | 97.9% | 60.4% |
| Random read, 4 KiB | 1 | 11,542 | 11,368 | 0.98× | 64.6% | 63.9% |
| Random write, 4 KiB | 1 | 10,064 | 9,877 | 0.98× | 68.6% | 66.5% |

Depth one in that implementation still paid for a round trip through the worker. Its absolute
throughput varied between boots, including on the single disk. The
measurements showed no consistent gain there. Both members matched after
every boot.

## Single requests

The [single-request path](../src/crates/layers/block/src/raid/batch/single.rs)
lets the task ringing the doorbell issue one eligible request directly.
It must be the queue's only request and the only one in the FIFO, with
no earlier batch executing. The state mutex must be available immediately.
Before the first write, the worker still persists dirty metadata. Maintenance,
FUA, flushes, stripes and deeper queues stay on the ordered path.

The array keeps a one-slot DMA window and a spare for retries (128 KiB).
An interrupt records a physical completion only in that window. It also
wakes the logical queue by entry number. The caller can reap without
waiting, and the same state machine drains the command before any
conflicting operation. Backpressure or a member failure wakes the worker.
The worker also checks once a second in case an owner stopped reaping.
The ten-second timeout starts at dispatch and includes all these steps.
The caller receives its buffer after both writes complete or the surviving
member persists the exclusion. A late interrupt can wake a reused queue
entry but cannot post data or a logical completion to it.

The [same-boot comparison](../tests/raid-bench.py) ran with `--qd1 --runs 6`.
Each round alternated the order of the single partition, the mirror with
direct dispatch disabled and the same mirror with it enabled. These are
median IOPS on QEMU AHCI with a 4 KiB block and a final flush timed separately.

| Random I/O | Single | Worker | Direct | Speedup over worker | Direct vs single |
|---|---:|---:|---:|---:|---:|
| Read | 30,429 | 10,093 | 25,263 | 2.50× | −17.0% |
| Write | 28,825 | 9,113 | 18,838 | 2.07× | −34.6% |

Median average latency fell from 97.8 to 38.7 µs for reads and from
108.4 to 52.0 µs for writes. The two data ranges matched after shutdown.
The benchmark uses a raw, unmounted data array. Measurements on files
also include the image mapping and fixed-buffer copy.

On a physical server with two Samsung MZ7GE900 SATA SSDs, the test alternated
`raid direct md0 off` and `raid direct md0 on` on an otherwise idle
896 MiB ext4 root. Each sample used a new 16 MiB scratch file, random
4 KiB I/O, depth one and two seconds of timed I/O. Four rounds yielded
these medians with the final flush timed separately.

| I/O | Worker IOPS | Direct IOPS | Gain | Mean latency, worker → direct | p99, worker → direct |
|---|---:|---:|---:|---:|---:|
| Read | 16,220 | 18,433 | 13.6% | 61.45 → 54.10 µs | 135.1 → 124.9 µs |
| Write | 26,764 | 31,574 | 18.0% | 37.15 → 31.45 µs | 42.95 → 39.9 µs |

Of 397,790 requests dispatched directly, 397,763 completed on that
path. Both modes ran on the same mirror and kernel. This comparison
measures the cost of the worker handoff. The server had no equivalent
single-drive test volume. After the runs, a full comparison of both
members completed successfully.

## Remaining work

- Test real controller failures, loss of a cable and power cuts with
  dedicated spare disks and an independent rescue console. Audit
  command completion on synchronous-only devices and cache flushes.
- Measure boot comparison and foreground latency on large NVMe and
  SATA roots. Evaluate a write-intent bitmap for large mirrors.
- Independent writers still need external fencing. A clean disk
  cannot establish freshness while its peer is absent.
