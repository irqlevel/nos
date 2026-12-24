# Installing a version of nos from a running nos

Design for x86-64. An operator can download a SquashFS file, install
another complete system alongside the one in use and boot it once.
No Linux tools or rescue boot are part of the update. A normal reboot
is required. Drain or stop guests first. Preserving running VMs across
a kernel change is a [separate project](05-live-update.md).

## Operator interface

The [operator guide](../docs/install.md#installing-a-complete-release-inside-nos)
describes the implemented commands. Use a fresh download path.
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

## Versioned kernel and module paths

Use one validated release ID across all paths. For unique release tags the
ID can be the version itself. To keep two builds of the same version,
append a short build digest. Pin the full digest in the manifest and
reject collisions. Allow only a bounded ASCII token beginning with a
letter or digit, made of letters, digits, dots, pluses, underscores and
hyphens. Reject untrusted path components and GRUB syntax.

```text
/boot/kernel64.<id>.elf
/boot/nos/<id>.manifest
/lib/modules/<id>/*.ko
/lib/nos/<id>/VERSION
/lib/nos/<id>/hvboot
/lib/nos/<id>/CLOUDHV.fd
/lib/nos/<id>/licenses/
/lib/nos/<id>/panel/bundle       (when present)
```

The booted version determines the module search path before the first
module load and before `/etc/rc`. Keep `/lib/modules/<id>/` directly
addressable. Resolve legacy `/lib/modules/<name>.ko` requests within
the running version. Similarly resolve `/VERSION`, `/lib/hvboot`,
`/lib/CLOUDHV.fd` and the other system assets under `/lib/nos/<id>/`.
Keep other files under `/lib` accessible. A change to the next boot
must never redirect subsequent module loads in a running
kernel. Use the same ID for the kernel and the files, including on fallback.
Keep `/etc`, host keys, network and RAID configuration, logs, VM disks,
NBS data and local files outside the versioned paths. Leave host microcode,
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
2. Extract only the system files in a bounded release manifest to fresh
   version-specific paths on the same ext4 filesystem. Reject aliases,
   path traversal, duplicate names, missing files and unexpected types.
   Verify the kernel footer, file sizes and digests, and each module
   against the **candidate's** ABI. A change of ABI between releases is
   valid when the whole set is installed. Preserve the running-ABI check
   on the existing kernel-only update path.
3. Keep the kernel and module directories immutable once published.
   Flush files and directories and verify the stored set. Publish the
   version by renaming the complete, flushed manifest into place **last**
   and syncing metadata. This is the single publication point across
   `/boot` and `/lib`. Incomplete files without a valid matching manifest
   cannot be listed as ready, activated or automatically loaded. A power
   cut or full disk leaves the last confirmed selection intact.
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
| Single disk and QCOW2, BIOS or UEFI | GRUB reads `/boot/kernel64.<id>.elf` on ext4. Keep a static loader with a validated selection and a fallback to the original kernel. |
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
Use the nos shell to extract the two sets of files and compare each file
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

The QEMU run used `v0.0.0-check` and `v0.0.1-test` with different kernels
and the same module ABI. Each set contained 19 modules. The harness
supplied the file manifests, which the guest wrote last. Both firmware
paths loaded `hello.ko` by its versioned path. The six boots after staging
returned the expected versions in order (old, trial, old, trial, new,
old). The shared file in `/etc` survived, and the base QCOW2 hash did
not change. This experiment predates the native boot selector.

## Native verification

The [version update test](../tests/version-update-test.py) drives the
real shell from QEMU. It uses overlays and a local HTTP server. The
single-disk, QCOW2, RAID1 and RAID0 runs covered both GRUB targets. A
separate RAID1 run changed the compiled ABI fingerprint. The old kernel
refused a module by explicit path and the new kernel loaded it by name.
An accelerated deadline test reset the trial and recovered the original
installation. A three-release run confirmed the first two, left the
third unconfirmed and restored the first from ext4 after its ESP slot
had been reused. The new system then started from the other disk.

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
