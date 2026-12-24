# Installing a version of nos from a running nos

Design for x86-64. An operator can download a SquashFS file, install
another complete system alongside the one in use and boot it once.
No Linux tools or rescue boot are part of the update. A normal reboot
is required. Drain or stop guests first. Preserving running VMs across
a kernel change is a [separate project](05-live-update.md).

## Operator interface

Proposed commands, pending implementation. Use a fresh download path.
The digest must come from a trusted copy of the release manifest.

```sh
wget https://github.com/irqlevel/nos/releases/download/<tag>/nos-x86_64.squashfs /update.sq
bootctl install /update.sq <sha256>
bootctl list
bootctl try <id>
reboot
```

Check the version actually running, storage, network access, required
modules and services. Confirm a successful trial within the existing
120-second deadline measured from the start of the boot.

```sh
bootctl status
version
bootctl commit
```

`bootctl rollback` selects the preceding confirmed release on the next
boot. An older retained version can also be tried by ID. Keep the existing
[bootctl kernel-only commands](../docs/install.md#kernel-updates-over-ssh)
for replacements with the same module ABI. Report the running, default,
previous, staged and one-shot selections separately. Installation alone
must leave the default unchanged.

## One immutable directory per version

Use a fixed-length lowercase hex ID derived from the image digest, plus
the full digest in the record. Check for collisions and refuse conflicts.
A tag or version string is a display name. It never becomes a path.

```text
/nos/versions/<id>/
    VERSION
    manifest
    boot/kernel64.elf
    lib/modules/*.ko
    lib/hvboot
    lib/CLOUDHV.fd
    lib/licenses/
    lib/panel/bundle       (when present)
```

The booted version determines the meaning of `/lib` and `/VERSION` before
the first module load and before `/etc/rc`. This preserves existing module
paths and keeps the running system unchanged during installation. A change
to the next boot must never redirect subsequent module loads in a running
kernel. Use the same ID for the kernel and the files, including on fallback.
Keep `/etc`, host keys, network and RAID configuration, logs, VM disks,
NBS data and local files outside this directory. Leave host microcode,
the installer kernel and the firmware's boot order alone. Rollback restores
system files only. It cannot undo incompatible changes to shared data.

The version selector belongs to GRUB and the system disk. UEFI boot
entries keep pointing to the same loader. A VM with a new variable store
must still pick the confirmed version. BIOS uses the same selection.
Keep the permanent selection separate from the flag GRUB clears on
each trial so even a failed flag write cannot erase the default.

## Install, try, confirm

1. Serialize changes with boot control. Pin the source file against
   writes while hashing and extracting. Validate its digest, format,
   architecture, space requirements and boot protocol. A SHA-256 from
   the same untrusted download provides no publisher authentication.
2. Extract only the system files in a bounded release manifest to a
   fresh staging directory on the same ext4 filesystem. Reject aliases,
   path traversal, duplicate names, missing files and unexpected types.
   Verify the kernel footer, file sizes and digests, and each module
   against the **candidate's** ABI. A change of ABI between releases is
   valid when the whole set is installed. Preserve the running-ABI check
   on the existing kernel-only update path.
3. Flush files and directories, verify the stored set and publish with
   a same-filesystem rename and durable metadata. A power cut or full disk
   must leave a completed version or an unreferenced staging tree.
   No selected version may depend on the downloaded SquashFS.
4. Stage the boot selection only after publication. Verify it by reading
   it back. The loader consumes and verifies the one-shot flag before
   booting the trial. A failed clear selects the confirmed version.
   A reboot without confirmation returns to that version. A software
   watchdog cannot reset a machine that hung before it was armed.
5. Commit only from the actual trial after checking its identity, root,
   module set and boot copies. Preserve the previous confirmed ID. Disarm
   the watchdog after the new selection is durable. Interrupted transitions
   must be recoverable from either complete version.
6. Retain the running, default, previous, armed, staged and installer
   versions. Only an explicit cleanup can remove other versions, including
   after a downgrade. Never reclaim a version referenced by either disk.

## Boot storage

| Layout | How GRUB gets the selected kernel |
| --- | --- |
| Single disk and QCOW2, BIOS or UEFI | GRUB reads the version directory on ext4. Keep a static loader with a validated selection and a fallback to the original kernel. |
| RAID1 and RAID0 | Stage the selected kernel in the inactive preallocated slot on both EFI System Partitions. Keep the full set of versions on the assembled ext4 root. |

For RAID, keep the [array and generation checks](../docs/install.md#boot-disk-maintenance).
The two 48 MiB slots per ESP are boot copies. Many versions can reside
on ext4. Reusing an inactive slot must preserve the previous release on
ext4 so it can be staged again. Bind each slot to an immutable version
record and kernel digest before arming it. Never reuse a stale binding
when doing a kernel-only update. Refuse an inconsistent identity before
loading any modules. Require a healthy, idle array when changing the
selection. Arm the boot ESP only. Verify both copies before committing,
update the other ESP first and detect or repair a split selection after
an interrupted commit. RAID0 still requires both members to boot.

New images and new installs should include initial boot metadata.
For an existing system, probe its capabilities before writing. A
compatible GRUB can be prepared from nos with a verified fallback.
Older RAID layouts without the reserved files need a separate migration
design. Never improvise FAT allocations or edit live MD members directly.

## What the first experiment tests

Use a disposable copy-on-write layer over a dual-firmware QCOW2. Start
nos, fetch two SquashFS files over a local network and check their hashes.
Use the nos shell to extract the two version trees and compare each file
to its build, then remove the downloaded archives. A test GRUB config
knows both IDs and passes the chosen ID in `nosver=`. For this experiment
the test driver reads that ID from `/proc/cmdline` and gives `insmod` the
full path of the selected module. Check the kernel's own `version` too.

Try the second version under BIOS and reboot without confirming. Verify
the first version returns. Try the second version again under UEFI,
confirm, reboot, then select the first version and reboot again. Check
that a file under `/etc` survives every transition. This tests selection
and coexistence. The native command, automatic module lookup, deadline
and paired ESP updates need the acceptance tests below.

## Acceptance checks

- Boot two real releases, including one with a different module ABI.
  Load a module using the ordinary `/lib/modules` path on each boot.
  Confirm the new version, reboot and roll back. Verify shared settings
  and data on every boot. Try a third release and reselect the oldest.
- Exercise SeaBIOS and OVMF on the same QCOW2 with fresh and reused
  variables, then single-disk installs, RAID1 and RAID0 through either ESP.
- Interrupt download, extraction, publication, slot writes and commit.
  Test a full disk, a corrupt archive, an incomplete module set, a stale
  slot binding, a failed flag clear, an expired trial and a degraded mirror.
  Check the default on the next boot and that failed attempts never load
  files from another release.
