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

Use NOS1 for new lazy mirrors. Keep Linux MD 1.2 for stripes and
interoperable mirrors so rescue Linux can mount the same root, check
it and rebuild a conventional mirror.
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
   MD mirrors need a full comparison. NOS1 compares outstanding regions.
   A dirty singleton needs rescue.
3. **Serve the stripe.** Reuse the same discovery, claims, root selection,
   status and installer. Require both roles and equal usable size. Linux
   stores zero in the RAID0 component size field on the tested profile,
   so derive the capacity from the two data areas. Split requests at
   chunk boundaries and stop the array on any I/O failure.
4. **Install and maintain.** Preview both disks before writing either.
   Create the array once and populate ext4 once. Use the assembled
   device in Linux for MD maintenance. Upgrade a NOS1 boot pair with
   `bootctl` inside nos.
5. **Recover online.** Each array owns a bounded queue and a worker.
   A background job compares or rebuilds a page under the same mutex
   as foreground writes. Only the authoritative member serves reads
   during recovery. Use the MD recovery offset on the copy, and trust
   it only when the events match and both members stopped cleanly.
   A clean survivor can start alone unless `raidstrict=on` was set.
6. **Keep arrays separate.** Reserve md0 for the root and md1 through
   md7 for explicitly requested UUIDs. Include both boot and data
   volumes in the installer. Recovery of an entire boot disk also
   requires GRUB and the ESP, handled by `nos-install replace` for MD.
7. **Queue independent mirror I/O.** The [worker](../src/crates/layers/block/src/raid/worker.rs)
   accepts up to 64 pending requests. The [pipeline](#pipelined-raid1)
   can run 32 reads or disjoint writes at once. A direction change,
   overlapping write, flush or FUA ends the group. Reads favor the
   less busy member. Each write must complete on both active disks
   or wait for the survivor to persist the exclusion of a failed
   peer. Scrub, rebuild and synchronous members use the
   ordered path. Contiguous transfers can reach 64 KiB on capable disks.
   Merge adjacent filesystem pages up to this limit when both their
   sectors and their bytes in the batch buffer are contiguous.

The [DMA window](../src/crates/layers/block/src/queue/window.rs) has one
buffer and two completion tags per slot. Allocate it at mirror assembly.
If allocation fails, continue serially. Full buffers of the mirror's
device queue move to the window during transfer. Both controllers
read the same allocation on writes. Short requests and fixed-address
callers use a private buffer per request. A timed-out DMA keeps its old
pages and completion tag. Return the slot's spare to the caller, retry
reads on the survivor, and switch to serial transfers. Device queue
completions now carry the current address, so rebuild modules with the
kernel. The MD format stays the same.

## Lazy initialization

The [installer](../scripts/nos-mirror.py) and [kernel](../src/crates/layers/block/src/raid/bitmap.rs)
use a distinct `NOS1` magic at sector 8. Its role table, event counters
and header checksum use the MD layout. Linux MD must never assemble
these devices because it would bypass the map and return stale data.

Starting at sector 16, each 512-byte sector contains a little-endian
CRC-32 over bytes 4 through 511, `MAP1`, the 16-byte array UUID, a
little-endian 64-bit sector index starting at zero and 480 bytes of
region flags, four regions per byte, low pair first. Each covers
64 KiB. Data begins at an aligned offset beyond the map. Only whole
regions are supported. Both maps fit in the reserved gaps on the
respective members. The live copy uses 32 KiB heap segments.

| Bits | Read | Write |
| --- | --- | --- |
| 00 | Return zeros | Fill all 64 KiB, flush data on both, then publish 11 |
| 01 | Serve either active member | Publish 11 durably before sending data |
| 11 | Serve either active member | Use ordinary mirrored writes, including direct I/O |
| 10 | Invalid | Reject the map |

Set the array header dirty before changing either data or map. At a
barrier drain outstanding I/O, flush data and only then return pending
entries to 01. A reset during publication can leave 00 opposite 11,
or 01 opposite 11. Take the union, compare those regions and make the
merged intent durable on both before resuming writes. A torn map,
unexplained allocation mismatch or unequal dirty data stops assembly.
The boot generation check runs before any metadata repair. A rebuild
copies initialized data only. Foreground first writes include all
padding on the shadow. Under the array mutex copy the complete current
map before flushing and promoting the target.

The historical performance measurements below use Linux MD metadata.
The NOS1 first-write and barrier costs have not been benchmarked on
those drives.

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

In `199b774e` the task ringing the doorbell could issue one eligible
request directly. The request had to be alone in the FIFO and in its
queue, with no earlier batch executing. The original implementation
used a single DMA slot and a spare for retries (128 KiB). The
[pipelined path](#pipelined-raid1) extends this to deeper queues.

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

## One GiB on two SATA SSDs

On two Samsung MZ7GE900HMHP SATA SSDs connected to AHCI, the cost of
mirroring depended on queue depth. Sequential writes at depth eight
reached 381.6 MiB/s on the mirror, within 1% of the single-drive mean.
At the same depth, random writes lost 28.8% and random reads lost 44.0%.
The [individual samples](raid1-metal.csv) include both SSDs, the mirror
and a Linux MD run on the same storage.

### Setup

Each SSD held two fully allocated temporary files on ext4. One provided
a single-drive target. The other held a mirror member with an additional
1 MiB for MD 1.2 metadata. Each target exposed exactly 1 GiB of data.
The test used a separate mirror and left the partition tables and the
installed root array out of the workload.

A disposable build of `199b774e` mapped the four files through the same
block adapter to AHCI, with both backing filesystems unmounted. It checked
the disk and partition identities and the contents of every page. It
also verified that extents were aligned, within bounds and free of
overlaps. Each request had to fit in a single extent. This temporary
mapping was specific to this boot and is absent from the shipped kernel.

After initial synchronization and a warm-up, one job ran for three
seconds per target, rotating the order over three rounds. Depth 16 ran
as a separate three-round series. The 4 KiB tests used random offsets
and the 32 KiB tests used sequential offsets. The sync rows used a blocking call
per operation. Other rows used asynchronous I/O. Writes ended with a
separate flush outside the timed interval. These are short runs over
a small range with no durability barrier per write.

A, B and RAID1 show median IOPS for each target. The change is
`100 × (RAID1 / ((A + B) / 2) − 1)` percent. The p99 column is
the median of the mirror's per-run 99th percentiles. Busy time includes
the load generator and background activity, with 100% per logical CPU
and 3200% for the whole host. The single-drive CPU column averages the
two single-drive medians. Each CPU sample spans 900 ms during the
run. The first nos QD16 mirror write missed that window, so its CPU
fields are empty and the CPU result uses two samples.

### nos with blkload

| I/O | QD | A | B | RAID1 | Change | p99 (µs) | Busy, single → mirror |
|---|---:|---:|---:|---:|---:|---:|---:|
| Read 4 KiB | 1 | 9,129 | 9,189 | 9,079 | −0.9% | 129.0 | 99.9 → 99.9 |
| Write 4 KiB | 1 | 36,098 | 36,645 | 32,988 | −9.3% | 37.8 | 99.9 → 99.9 |
| Read 4 KiB | 8 | 59,026 | 59,136 | 33,099 | −44.0% | 335.8 | 99.9 → 107.6 |
| Write 4 KiB | 8 | 80,882 | 81,142 | 57,654 | −28.8% | 143.3 | 99.9 → 119.6 |
| Read 4 KiB | 16 | 87,744 | 88,026 | 49,732 | −43.4% | 417.7 | 99.9 → 109.0 |
| Write 4 KiB | 16 | 80,875 | 81,211 | 65,154 | −19.6% | 270.3 | 99.9 → 116.0 |
| Read 4 KiB | 32 | 88,014 | 88,168 | 69,756 | −20.8% | 573.4 | 32.9 → 107.9 |
| Write 4 KiB | 32 | 80,876 | 81,060 | 69,900 | −13.7% | 516.0 | 28.0 → 115.3 |
| Read 32 KiB | 8 | 16,335 | 16,229 | 19,007 | +16.7% | 466.9 | 99.9 → 54.9 |
| Write 32 KiB | 8 | 12,321 | 12,308 | 12,212 | −0.8% | 1474.5 | 97.2 → 36.2 |
| Read 4 KiB sync | 1 | 8,965 | 9,000 | 8,849 | −1.5% | 135.1 | 99.9 → 3.3 |
| Write 4 KiB sync | 1 | 34,317 | 33,368 | 31,376 | −7.3% | 39.9 | 99.9 → 14.6 |

The mirror used direct dispatch for eligible single requests. At QD1
the asynchronous load occupied about one logical CPU on both paths.
The [load generator](../src/crates/modules/storage/blkload/src/lib.rs)
polls for up to 200 µs before sleeping. Dividing busy time by logical
IOPS gives an estimated 27.5 → 30.3 CPU µs per random write at QD1,
12.3 → 20.7 at QD8 and 3.5 → 16.5 at QD32. The QD32 difference is
0.87 logical CPUs, or 2.73 percentage points of host capacity. The
RAID worker alone accounted for 21.7% of one CPU there. These figures
include time spent polling and reflect different achieved IOPS.

At QD8 the random write penalty ranged from 27.8% to 29.0% across the
three paired rounds. The sequential read gain was less stable, ranging
from 0.7% to 17.3%. A full comparison of each mirror completed after
the runs.

### Linux MD with fio

Ubuntu 26.04.1 ran kernel 7.0.0-42-generic with 32 logical CPUs and
`mq-deadline`. After the nos shutdown, the file extents still matched
the original allocation and the two 1 GiB payloads had identical SHA-256
digests. All four loop devices used 512-byte sectors and had direct
I/O enabled. mdadm 4.5 assembled the existing nos
mirror with both roles active. Its payload offset was 2048 sectors.

fio 3.41 used one thread, direct I/O, a 1 GiB range, time-based runs
and `norandommap`, with `libaio` for asynchronous I/O and `psync` for
blocking I/O. The harness called `fsync` on the block device after
each write run. Linux busy time comes from system-wide `/proc/stat`
deltas excluding idle and I/O wait. nos uses the non-idle task total
from `top`. These counters account for interrupts differently. In the
CSV, `worker_pct` is the nos RAID workers' share and `fio_pct` is
fio's own user plus system percentage. The Linux `A_ratio` and `B_ratio`
columns show physical bytes per logical byte in the tested direction.
Other activity on the same disks can also contribute.

Compare the mirror with its own single-drive controls in each system.
Linux ran through loop and ext4 on mounted filesystems. In nos the
adapter translated offsets without a filesystem in the I/O path. The
difference between kernels includes the generators, drivers and those
extra layers. It cannot establish the isolated CPU cost of MD on raw
partitions.

| I/O | QD | A | B | RAID1 | Change | p99 (µs) | Busy, single → mirror |
|---|---:|---:|---:|---:|---:|---:|---:|
| Read 4 KiB | 1 | 6,106 | 5,843 | 5,978 | +0.1% | 197.6 | 25.5 → 26.6 |
| Write 4 KiB | 1 | 13,764 | 16,031 | 9,495 | −36.3% | 127.5 | 45.0 → 88.8 |
| Read 4 KiB | 8 | 40,950 | 44,679 | 48,847 | +14.1% | 248.8 | 128.8 → 171.0 |
| Write 4 KiB | 8 | 78,582 | 78,528 | 62,514 | −20.4% | 199.7 | 161.1 → 262.1 |
| Read 4 KiB | 16 | 73,094 | 72,549 | 92,243 | +26.7% | 261.1 | 158.8 → 219.9 |
| Write 4 KiB | 16 | 80,139 | 80,152 | 64,850 | −19.1% | 370.7 | 160.5 → 265.4 |
| Read 4 KiB | 32 | 84,508 | 84,137 | 120,351 | +42.7% | 391.2 | 158.8 → 271.0 |
| Write 4 KiB | 32 | 78,791 | 80,025 | 70,475 | −11.2% | 741.4 | 170.5 → 273.2 |
| Read 32 KiB | 8 | 16,455 | 16,429 | 16,433 | −0.1% | 544.8 | 88.3 → 94.4 |
| Write 32 KiB | 8 | 12,503 | 12,539 | 12,396 | −1.0% | 1794.0 | 74.4 → 125.5 |
| Read 4 KiB sync | 1 | 7,456 | 7,549 | 7,166 | −4.5% | 177.2 | 16.1 → 17.8 |
| Write 4 KiB sync | 1 | 20,101 | 20,924 | 16,424 | −19.9% | 76.3 | 50.5 → 77.8 |

The physical counters showed a full copy on each disk for every mirrored
write run. At QD32 the median random write rates were close, 69,900 IOPS
in nos and 70,475 in Linux. The Linux write penalty ranged from 5.9% to
18.9% across paired rounds. Linux used about 21.5 → 38.8 CPU µs per
logical write at QD32, including loop and fio. Its host busy time rose
by 3.21 percentage points. Both the write penalty and the extra CPU
time varied with queue depth.

Linux distributed QD32 random reads almost evenly but throughput varied
widely. The three mirror runs reached 129,846, 120,351 and 64,665 IOPS,
with the last one slower than either single SSD. In nos the QD32 read
penalty held between 19.6% and 21.2% in all three rounds. After stopping
the test array in Linux, the two full payload digests matched again.

## Pipelined RAID1

The [direct path](../src/crates/layers/block/src/raid/batch/direct.rs)
lets one kernel queue drive up to 32 independent requests on a mirror.
On each kick it takes a compatible prefix from the array FIFO. No
request can pass a published batch, another queue, a flush, FUA, a
change of direction or overlapping writes. The first write still
waits for the worker to mark the array dirty. Maintenance and stripes
keep their ordered paths. `raid direct mdN off` selects worker dispatch
until explicitly enabled or rebooted.

The caller and the [worker](../src/crates/layers/block/src/raid/worker.rs)
share one [DMA window](../src/crates/layers/block/src/queue/window.rs)
per mirror. Its 32 slots of 64 KiB and one retry buffer cost 2112 KiB.
The worker keeps its separate scratch page allocation. If window
allocation fails, the worker can still transfer one request at a time.

Each [slot](../src/crates/layers/block/src/raid/batch.rs) tracks the
members awaiting submission, those performing DMA and those that
succeeded. A read goes to the member with fewer outstanding commands,
counting those staged in the same kick. Ties alternate. Both write
commands share the same allocation. On a healthy mirror a completed
read or a write acknowledged by both members can return its buffer as
soon as its own tags clear. The next kick can reuse that slot while
other commands are still outstanding. A busy device gets another
chance on completion without resubmitting a successful leg.

Each physical completion wakes the logical queue by entry number. Only
the slot owner can publish a logical completion. A failed command
stops direct admission. The worker or an exclusive caller drains the
window and persists membership changes before acknowledging surviving
writes. The idle worker checks once a second without draining an active
queue on every tick. Deferral is capped by the oldest slot, so a busy
peer cannot hide a stuck command. After a temporary conflict, the
worker can return the final compatible group to its owner. The issued
counter includes these handoffs. The inline completion counter counts
requests reaped by the owner. Each slot has a ten-second timeout.
A timed-out controller keeps its DMA pages and completion entry pinned.
The surviving member can retry a read into fresh memory. A late interrupt
can wake the owner but cannot inject data into a reused slot.

### Pipeline measurements on SATA

The [252 samples](raid1-pipeline.csv) for `a17b43ce` repeat the [1 GiB experiment](#one-gib-on-two-sata-ssds)
on the same server. Each target ran for three seconds per sample over
three rounds with the device order rotated. Each single-drive control
used its own file. The old column uses the prior nos mirror medians from
`199b774e`. Those runs used different temporary files in an earlier boot.
The single column averages the new medians for the two individual SSDs.
All throughput columns in the following tables are in logical IOPS.
The RAID1 p99 column is the median of the three per-run percentiles.
These results include submission, completion and polling, with the
final flush measured independently.

| Random 4 KiB | QD | Old RAID1 | Single | RAID1 | vs single | vs old | RAID1 p99 (µs) |
|---|---:|---:|---:|---:|---:|---:|---:|
| Read | 1 | 9,079 | 9,143 | 9,014 | −1.4% | −0.7% | 124.9 |
| Write | 1 | 32,988 | 36,879 | 32,417 | −12.1% | −1.7% | 37.8 |
| Read | 8 | 33,099 | 59,054 | 66,247 | +12.2% | +100.1% | 176.1 |
| Write | 8 | 57,654 | 81,204 | 76,753 | −5.5% | +33.1% | 143.3 |
| Read | 16 | 49,732 | 88,242 | 117,203 | +32.8% | +135.7% | 217.0 |
| Write | 16 | 65,154 | 81,170 | 79,967 | −1.5% | +22.7% | 249.8 |
| Read | 32 | 69,756 | 88,136 | 175,810 | +99.5% | +152.0% | 286.7 |
| Write | 32 | 69,900 | 81,178 | 80,139 | −1.3% | +14.6% | 499.7 |

With the fixed poll, QD32 random read throughput nearly doubled versus
one SSD. QD8 random write overhead fell from 28.8% to 5.5%. The QD1
write median was 1.7% lower than in the earlier boot and 12.1% below
the new single-drive baseline. The sequential 32 KiB QD8 tests reached
799.7 MiB/s on reads and 382.0 MiB/s on writes, a 56.6% gain and a
0.2% loss versus one SSD, respectively.

The CSV has four policies. Blocking uses one synchronous request at a
time. Fixed is the original 200 µs poll and is the basis of the table
above. The pilot used an adaptive poll capped at 32 µs regardless of queue
depth. It ran interleaved with fixed polling. The final adaptive policy
ran in a separate series in the same boot after reloading only the
`blkload` module. It also avoids ringing the doorbell when there is
nothing new to submit. Its first CPU sample on SSD A for 4 KiB QD1
writes missed the timed interval. Row 184 retains the I/O data, with
two samples available for that CPU median.

| Random 4 KiB | QD | Single | RAID1 | vs single | Busy, single → mirror (%) | Mirror CPU µs/I/O, fixed → adaptive |
|---|---:|---:|---:|---:|---:|---:|
| Read | 1 | 8,809 | 8,755 | −0.6% | 4.3 → 5.9 | 110.8 → 6.7 |
| Write | 1 | 32,023 | 30,760 | −3.9% | 15.1 → 23.0 | 30.8 → 7.5 |
| Read | 8 | 57,510 | 64,570 | +12.3% | 28.7 → 35.4 | 15.1 → 5.5 |
| Write | 8 | 81,153 | 80,341 | −1.0% | 37.5 → 63.3 | 13.5 → 7.9 |
| Read | 16 | 88,054 | 114,585 | +30.1% | 41.7 → 55.1 | 8.5 → 4.8 |
| Write | 16 | 81,182 | 80,918 | −0.3% | 38.2 → 71.2 | 12.7 → 8.8 |
| Read | 32 | 88,574 | 175,908 | +98.6% | 33.0 → 75.9 | 5.7 → 4.3 |
| Write | 32 | 81,188 | 80,910 | −0.3% | 29.9 → 74.2 | 12.5 → 9.2 |

Busy time is the non-idle task total in a 900 ms sample. One logical
CPU is 100%. The last column estimates busy microseconds per logical
I/O from the median busy percentage and median IOPS. This includes
time spent actively waiting in `blkload`. Comparing the mirror with its
single-drive control at the same queue depth measures different achieved
I/O rates. It does not isolate RAID instructions at a fixed I/O rate.

At QD32 the adaptive policy reduced mirror write busy time from
100.3% to 74.2% of one logical CPU. The difference from a single SSD
was 1.39 percentage points of the 32-CPU host, above a one-point goal.
At QD1 the relative write loss fell to 3.9% partly because a single
SSD also slowed down. The mirror wrote 30,760 IOPS with adaptive
polling versus 32,417 with fixed polling. Keep the two policies
separate when comparing results.

On the test server both arrays completed a full comparison after the
runs. The [QEMU benchmark](../tests/raid-bench.py) supports
`--pipeline` for repeating the dispatch and polling comparison on
disposable images.

## Remaining work

- Test real controller failures, loss of a cable and power cuts with
  dedicated spare disks and an independent rescue console. Audit
  command completion on synchronous-only devices and cache flushes.
- Measure boot comparison and foreground latency on large NVMe and
  SATA roots. Evaluate a write-intent bitmap for large mirrors.
- Independent writers still need external fencing. A clean disk
  cannot establish freshness while its peer is absent.
