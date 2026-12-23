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
   and bound asynchronous member I/O using private DMA pages.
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

## Remaining work

- Test real controller failures, loss of a cable and power cuts with
  dedicated spare disks and an independent rescue console. Audit
  command completion on synchronous-only devices and cache flushes.
- Measure boot comparison and foreground latency on large NVMe and
  SATA roots. Evaluate a write-intent bitmap for large mirrors.
- Independent writers still need external fencing. A clean disk
  cannot establish freshness while its peer is absent.
