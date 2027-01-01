# Install: nos on a server

How to put nos on a bare-metal x86-64 server from a release, boot it, update
it and get back out. The unit is the **system image**, `nos-x86_64.squashfs`:
the kernel, every module built with it, the GRUB entries that boot it, a
default `/etc/rc` and `nos-install`, the script that pours it onto a
partition. The server keeps its own Linux and its own GRUB; nos gets a
partition of its own and an entry in that GRUB, and boots **once** when asked,
so a nos that never comes up is a reset away from the server's own system --
and one that panics resets itself, ten seconds after its report (`panic=10`).

That is how the Hetzner boxes in [Real hardware](real-hardware.md) run nos.
They were set up by hand, before this existed; a new machine is set up as
below.

A server can also be nos's alone: a whole disk made nos's own, with a GRUB
of its own that boots nos and nothing else -- from the provider's rescue
system, with one command,

```sh
curl -fsSL https://nos-os.tech/install.sh | sh
```

or from the **installer ISO** a provider's virtual media boots
([A disk of its own](#a-disk-of-its-own),
[From a provider's rescue system](#from-a-providers-rescue-system),
[From an ISO](#from-an-iso)).
There is no system of the server's to fall back to then: the way back in
is the provider's rescue system or its console.

## What the server needs

nos boots on what it has drivers for, and a server's only console is its
network, so check these before anything else. `nos-install` looks for each
and says what it finds -- the partition it refuses, the rest it warns of --
but cannot fix any of them:

- **An NVMe, a virtio or a SATA disk** for nos's partition. Those (and
  virtio-scsi) are the disks nos reads; a SATA disk behind an AHCI HBA (PCI
  class 0106 -- Linux binds `ahci`) or a controller the firmware leaves in
  IDE mode (0101 -- `ata_piix`). Behind a RAID controller, GRUB still loads
  the kernel -- it reads disks through the firmware -- but nos finds no root
  there: no modules, no `/etc/rc`, no sshd.
- **A network card nos drives**: Realtek RTL8168 or RTL8125, Intel 82576,
  I210, I211 or I350 (the `igb` driver), Intel X552 or 82599ES SFP+
  with 10G DAC (the `ixgbe` driver),
  Intel 82574L (the `e1000e` driver), Mellanox ConnectX-3 or ConnectX-3 Pro
  Ethernet (`mlx4`), ConnectX-6 Lx physical functions (`mlx5`, polled), or virtio-net. With any other, nos boots and nobody can reach it. A network
  that hands out no address by DHCP is given one with
  `--ip A.B.C.D/N --gw A.B.C.D --dns A.B.C.D` -- what its Linux has
  statically -- or `--network-here`, which takes this Linux's: written to
  nos's `/etc/net.toml` ([The network](#the-network)).
- For a shared host, a **plain partition** of at least 64 MiB (256 MiB
  is comfortable). A whole disk install can also use
  [two dedicated disks for RAID1 or RAID0](#two-disks-for-the-system).
- **Linux booting with GRUB 2**, BIOS or UEFI, with **Secure Boot off**: nos
  is a Multiboot2 kernel, and a GRUB under Secure Boot's lockdown refuses to
  load one. `nos-install` runs under that Linux, as root, and wants
  e2fsprogs, util-linux, GRUB's tools (`grub-editenv`, `update-grub` or
  `grub-mkconfig`) and either squashfs support in the kernel or
  `unsquashfs` -- all of them are on a stock Ubuntu or Debian. A disk of
  nos's own needs no Linux of the server's: a rescue system's will do, or
  the installer's own, and Secure Boot off all the same.

## Release files

Each tag publishes the x86-64 installer `nos-installer-x86_64.iso`,
the system image `nos-x86_64.squashfs`, the [two VM disks](run.md#release-disks),
the [nosctl binaries](nosctl.md#install) for Linux x86-64, Linux ARM64 and
macOS Universal 2, and one `SHA256SUMS` for all seven payloads. The ISO contains the same SquashFS at its root.
Use the installer menu to try nos without installing.

To extract one file in a running nos, give the image a path on a
mounted filesystem and choose a new output name. Verify the input with
`sha256` against the release's manifest before loading any code.

```sh
image ls /install.iso
image extract /install.iso /nos-x86_64.squashfs /system.sq
image ls /system.sq /lib/modules
image extract /system.sq /lib/modules/hello.ko /hello.ko
image extract /system.sq /boot/kernel64.elf /candidate.elf
```

| Path in the release SquashFS | Contents |
| --- | --- |
| `/boot/kernel64.elf` | x86-64 boot kernel with the bootctl footer |
| `/boot/nos.manifest` | Files, sizes, digests and module descriptors for native x86-64 upgrades |
| `/lib/modules/` | x86-64 loadable modules |
| `/release/kernel-x86_64.elf` | x86-64 kernel with debug information |
| `/release/arm64/kernel-arm64.elf` | ARM64 kernel with debug information |
| `/release/arm64/boot/nos-arm64.img` | ARM64 Linux-protocol Image |
| `/release/arm64/lib/modules/` | ARM64 loadable modules |
| `/release/install.sh` | installer pinned to this release |
| `/release/panel.tar.gz` | management panel bundle |

`nos-install` leaves `/release` in the image. An existing Linux system
can use `unsquashfs -cat nos-x86_64.squashfs lib/modules/hello.ko >hello.ko`.
On older versions of nos, extract on Linux and copy the result via SCP.

The built-in reader supports ISO 9660 with single extents and inline
Rock Ridge names and SquashFS 4 with gzip and 4–256 KiB blocks.
Each call lists one directory or extracts one regular file of up to
512 MiB. Use paths without whitespace. There is no recursive unpack or
symlink traversal. An I/O error can leave an incomplete output file.
Remove it before retrying.

## The image

From a release -- every tag `v*` builds one (`.github/workflows/release.yml`):

```sh
wget https://github.com/irqlevel/nos/releases/latest/download/nos-x86_64.squashfs
wget https://github.com/irqlevel/nos/releases/latest/download/SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
```

Or built from the tree: `make image` on Linux with the toolchain, or
`scripts/build-image.sh` anywhere Docker runs (`--clean` builds from nothing,
as a release does). Either leaves `nos-x86_64.squashfs` at the top of the
tree.

What is in it:

| Path | What |
|---|---|
| `/boot/kernel64.elf` | the kernel |
| `/boot/grub/nos.cfg` | its GRUB entries, `nos` and `nos (next)`, with the command line the kernel was built to read |
| `/lib/modules/*.ko` | every module built with that kernel, so every one of them loads into it ([Modules](modules.md)) |
| `/lib/hvboot` | the loader `hv` boots a guest's own kernel with, of the same build as `hv.ko`: the kernel of every VM `hv create <name> <url>` makes ([The hypervisor](hypervisor.md#a-guests-own-kernel-pvh-and-hvboot)) |
| `/lib/CLOUDHV.fd` | OVMF's CloudHv UEFI guest firmware, from the pinned EDK2 source ([Build](build.md#cloudhv-guest-firmware)); the platform it needs is [`plans/windows.md`](../plans/windows.md) |
| `/lib/licenses/CLOUDHV` | the firmware's EDK2, Xen and LZMA notices |
| `/lib/licenses/CRYPTOGAMS` | the license of the CRYPTOGAMS assembly the kernel and its modules run -- ChaCha20-Poly1305's ([HTTPS](tls.md#the-assembly)) -- which asks a binary handed out to carry it |
| `/lib/licenses/MLX4`, `MLX4-NOTICE` | the MIT license and hardware-source acknowledgement of stormnic-mlx4, whose ConnectX-3 protocols the `mlx4` driver adapts |
| `/lib/licenses/MLX5`, `MLX5-NOTICE` | stormnic-mlx5 license and hardware acknowledgements |
| `/etc/rc` | the default boot script loads `nosh.ko`, `deploy.ko`, `sshd.ko` and `edit.ko` and starts SSH |
| `/lib/setup/` | [Deployment scripts](deploy.md) and example TOML files |
| `/etc/setup/` | Local SSH inventory, service settings and recipe overrides, retained during updates |
| `/nos-install` | the installer, the one that knows this image |
| `/nos-setup` | the installer's dialog, the ISO's, run in a provider's rescue system from the image mounted ([From a provider's rescue system](#from-a-providers-rescue-system)); like `nos-install`, it stays in the image |
| `/VERSION` | `version=`, `revision=` (what `version` prints in nos), `arch=`, `module_abi=` |

Nothing in it belongs to a machine: no host key, no authorized key, no
address. Owners, times and modes are fixed, so a build makes the same bytes
every time, and the image's sha256 names what is in it.

## Pouring it onto a partition

As root, on the server:

```sh
mount -o loop,ro nos-x86_64.squashfs /mnt
/mnt/nos-install install /dev/nvme0n1p4 --ssh-key /root/.ssh/authorized_keys
umount /mnt
```

`--ssh-key` takes a `.pub` file, an `authorized_keys` file or the key line
itself, and may be given more than once. nos's sshd takes `ssh-ed25519` keys
only: of a file, `nos-install` takes those and says which lines it left out
(another kind of key, or options in front of one); a key given as a line of
another kind, or a file with no `ssh-ed25519` key in it, it refuses. It is
optional -- but without one sshd lets nobody in, and with the UDP shell off as
well, a booted nos has no way in at all.

What `install` does, in order, stopping at the first thing that is wrong:

1. Checks the image (`/VERSION`, the kernel, the modules; for this machine's
   architecture; nothing in it this `nos-install` does not know where to
   put, which it would leave out -- an image newer than it, whose own
   `nos-install` does) and the partition: a block device, not a disk with
   partitions on it, not held by md, LVM or the device mapper, not one of the
   running system's filesystems. Warns when the disk is not NVMe or virtio,
   when no network card nos drives is there, when Secure Boot is on.
2. A partition with nothing on it gets an ext4 filesystem labelled `nos`:
   its features named one by one from none, as nos's ext4 writes them and
   GRUB 2.06 reads them, nothing this machine's `mke2fs.conf` would add, its
   inode tables and journal written whole (docs/filesystems.md). One that
   has an ext4 or an ext2 nos can write -- an install before ext4 made an
   ext2 -- keeps everything on it, its journal replayed first where nos
   left it without unmounting; one with anything else is refused, unless
   `--format` says to make a new filesystem in its place -- which loses
   what was there.
3. Mounts it and puts the kernel, the modules, hvboot, CloudHv, the licenses,
   `nos.cfg` and `/VERSION` there. On a partition that had them, the old
   ones but
   `nos.cfg` go to `.prev`, together, for `rollback`. `/etc` is the
   machine's: the image's `/etc/rc` goes in only where there is none, and
   the keys are added to `/etc/ssh/authorized_keys`. The machine's
   microcode -- Intel's file for
   its CPU from `/lib/firmware/intel-ucode`, which the server's own system
   keeps current -- goes to `/boot/ucode`, which GRUB loads beside the
   kernel; with none there (an AMD CPU, no `intel-microcode` package), nos
   runs firmware's.
   A seed for the random pool goes to `/etc/random-seed`, 64 bytes from
   this machine's `/dev/urandom`: on a CPU with no random instruction it is
   what sshd's keys come from ([Randomness](random.md)).
4. Writes `/grubenv` on it -- this machine's kernel parameters, and the
   one-shot flag -- and checks the filesystem with `e2fsck`, before the
   write and after it.
5. Writes `/etc/grub.d/42_nos`, which finds the partition by its UUID, and
   runs `update-grub` (or `grub-mkconfig`); then checks `grub.cfg` has it.

The server's default boot entry does not change.

| Option | |
|---|---|
| `--ssh-key KEY` | a key sshd lets in (above) |
| `--udpshell[=PORT]` | the UDP shell, on 9000 or PORT. **Off unless given**: it runs any command for anyone who can send the machine a datagram ([UDP shell](udp-shell.md)) |
| `--netconsole IP:PORT` | the kernel log, over UDP, to IP:PORT ([Netconsole](netconsole.md)) -- the one way to see a boot that dies after the network is up |
| `--cmdline "ARGS"` | more kernel parameters ([Kernel parameters](kernel-parameters.md)) -- not `ip=`, `gw=`, `dns=` or `dhcp=`, which are the options below |
| `--ip A.B.C.D/N`, `--gw A.B.C.D`, `--dns A.B.C.D` | nos's address on a network with no DHCP server, its gateway and its DNS server, in `/etc/net.toml` ([The network](#the-network)); `--dns` alone, or with `--dhcp`, is the DNS server asked in place of the lease's |
| `--dhcp` | nos's address by DHCP, at every boot: what `/etc/net.toml` says when no option of the network is given |
| `--network-here` | the address, gateway and DNS server this Linux has (below) |
| `--panel` | the management panel (below); `--no-panel` takes `api panel create` out of `/etc/rc` again |
| `--cluster --hostname NAME` | prepare an IPC identity and the registry, RDB, control, VNet and hypervisor services |
| `--api --api-allow IP[/N] --api-admin-key HEX` | start the management API on TCP 39234 and enroll the operator by public SPKI fingerprint |
| `--api-listen ethN` | choose an external management NIC instead of the default route's NIC |
| `--nbs` | NBS prepared at every boot (below); `--no-nbs` takes its lines out of `/etc/rc`, keeping `/etc/ipc` and NBS's state |
| `--nbs-host NAME` | this host's unique name in the cluster, with `--nbs`: lowercase letters, digits and `-`, up to 63 characters; without it, this Linux's hostname, sanitized |
| `--format` | a new filesystem on the partition, even over one there |
| `--boot-once`, `--reboot` | boot nos once, the next time -- and reboot now |
| `--image FILE` | the image, when this `nos-install` is not the one inside it |

### A host for nosctl

Use the same image and flags for the first host and each additional
host. Assign a unique `--hostname` to each. Choose 1 to 63 lowercase
letters, digits or dashes. The name `context` is reserved by nosctl.
The name is the host's IPC identity. The installer refuses a different
`--hostname` on a configured root. Keep the same disks and the same
IPC and API identities on updates. Never copy a booted host's root to
a new member.

On the workstation generate an operator identity once and print the
public fingerprint. Reuse an existing identity if available.

```sh
nosctl keygen operator ~/.config/nos
nosctl fingerprint ~/.config/nos/operator.crt
```

On the target's rescue Linux set `PIN` to the 64 hex digits above.
Use the address the host sees for your workstation. The example uses
the rescue system's network and a dedicated disk. Review the disk ID,
network and API settings in the preview.

```sh
/mnt/nos-install disk "/dev/disk/by-id/${DISK_ID:?choose the target disk}" --dry-run --wipe \
  --network-here --ssh-key /root/.ssh/authorized_keys \
  --cluster --hostname node1 \
  --api --api-listen eth0 --api-allow 10.0.0.100 --api-admin-key "$PIN"
```

Here `/mnt` holds the mounted system image. The [rescue
installer](#from-a-providers-rescue-system) takes the same arguments
starting at `disk`. **Dropping `--dry-run` erases the entire selected
disk.** Keep console access and check that the SSH file contains your
Ed25519 public key. Never send the operator's private key to the host.

`--cluster` prepares `ipcnet`, `cluster`, `rdb`, `control`, `vnet` and
`hv`. Add `--nbs` for storage services or `--panel` for the panel VM.
Cluster creation, joining, storage membership, device registration and
enabling automatic power management are separate operator actions.

`--api` requires both an explicit IPv4 address or subnet and the operator
fingerprint. Repeat `--api-allow` for up to 64 sources (prefixes 1 to
32). Omit `--api-listen` to use the default route's interface. The API
keeps `hv0` for the panel, initially with an empty allowlist on fresh
installs. Panel creation adds the panel address. An update without
`--api` leaves API access unchanged. An explicit enrollment retains other
clients and refuses a conflicting `operator`, port, listener or external
allowlist. Review custom configurations on the host.

On first boot verify the **host** fingerprint with `api cert` on
the trusted console. [Enroll the host](nosctl.md#first-host-and-additional-nodes)
and bootstrap only the first member. The panel VM is optional.

### The management panel

The interactive installer, both from `curl ... | sh` and from the ISO, asks
**Install the management panel?** The default is **No**; choosing **Yes** has
the same effect as `--panel` below. An ISO built with answers takes
`panel=yes`; left out or `panel=no`, no panel is installed.

`--panel` gives the machine the management panel: a VM of nos's own, which
manages it in a browser ([The management panel](api.md#the-management-panel)).
nos-install makes root's password for it, prints it once with where the panel
will be, and keeps only its scrypt hash, in `/etc/api/panel.pass` on the
partition; and it gives `/etc/rc` the lines that load hv and the host API
and run `api panel create`, each added only where the file does not have it:

```
nos-install: the panel: https://203.0.113.5:39233 once nos has made it, minutes after its first boot
nos-install: the panel's user is root, its password qD1Rf...
nos-install: that password is printed this once: /etc/api/panel.pass on /dev/nvme0n1p4 has its hash alone
```

At nos's first boot `api panel create` downloads Debian's cloud image and the
panel's bundle -- the release's, which the image names in `/lib/panel/bundle`
-- and makes the VM; the panel is up once its VM has installed it, minutes
later, its certificate the one `api panel` prints the fingerprint of. An
update with `--panel` keeps the password there is. `python3` is needed for
the hash (`hashlib.scrypt`): the ISO carries it, and the one-line installer
installs it with the other missing packages where apt-get or pacman is available.

### NBS alongside the panel

The dialog offers **Prepare a cluster host for nosctl?** independently
of **Install the management panel?**. Selecting either path offers
**Enable NBS (replicated block storage)?**. A compute host can skip NBS.
In the [ISO answers](../scripts/installer/answers.example), `nbs=yes`
requires `cluster=yes` or `panel=yes`. Use the same `hostname` for NBS
when preparing a cluster host. Older `panel=yes` installations may use
`nbs_host` or the sanitized Linux hostname. Direct invocations accept
`--nbs [--nbs-host NAME]` on `install`, `disk` and `update`.

Install every host alike. The option writes `/etc/ipc/hosts.toml` once, with
the host's name, a fresh random cluster id and the default route's `ethN` from
`/etc/net.toml`; a later `cluster join` replaces that id and adds the peers. An
update never replaces the file. The interface can be changed there before a
host joins, for example to a private network's NIC. `/etc/rc` is given:

```
insmod /lib/modules/ipcnet.ko
ipcnet start
insmod /lib/modules/cluster.ko
insmod /lib/modules/rdb.ko
insmod /lib/modules/control.ko
insmod /lib/modules/nbs-mds.ko
insmod /lib/modules/nbs-cs.ko
```

The installer **creates no cluster and adds no storage device**. With
nosctl follow [device registration](nosctl.md#register-an-nbs-device).
When using the panel instead, follow these steps on its Cluster and
Block storage pages.

1. On the first host, **Cluster → Init**. Invite each other host, and answer
   **Join** on that host ([The cluster's registry](cluster.md#using-it)).
2. On the first host, **Block storage → Init**, then **Add host** for every
   other member.
3. On each host, **Block storage → Add device** for its `nos-data` partition.
   Adding a device formats it as NBS's; the installer never does this itself.

NBS places every chunk on **three different hosts**: a prepared one- or
two-host cluster cannot create volumes yet. See [NBS](nbs.md#using-it).

## Booting nos

```sh
nos-install boot --reboot      # or --reboot on install or update
```

`boot` sets `nos_next=nos` in the partition's `/grubenv`. At the next boot
GRUB reads it in `42_nos`, makes the `nos` entry the default for this one
boot, and **clears it before loading anything**; the server's own first
entry stays the fallback. So:

- a nos that comes up stays up until it reboots, and `reboot` in it goes back
  to the server's own system;
- a nos that does not come up -- a panic, a hang, a kernel GRUB cannot load
  -- is followed by the server's own system after a reset (Hetzner's robot
  can do one), with nothing left to undo.

On a server with nobody to reset it -- no robot, no BMC -- give a boot that
tries something `--cmdline deadman=N` as well: a nos that has not been told
`deadman off` N seconds into its boot panics, and `panic=10` resets it, so one
that never reached the network is back on the server's own system by itself
([Kernel parameters](kernel-parameters.md)). Not on a machine that boots nos
every time, unless its `/etc/rc` calls it off.

The kernel's command line is `root=UUID=<the partition> dhcp=auto dns=on
panic=10` and whatever this machine was given (`--udpshell`, `--netconsole`,
`--cmdline`) -- `panic=10` resets a nos that panics ten seconds after its
report, to the server's own system after a one-shot boot. nos mounts the partition read-write as its root, takes
the interfaces' settings from `/etc/net.toml` there -- addresses by DHCP, or the
static one the install was given ([The network](#the-network)) -- and runs `/etc/rc`, whose `sshd start` makes the host key the
first time -- from the kernel's entropy pool, into
`/etc/ssh/ssh_host_ed25519_key`, kept there for every boot after -- and lets
in the keys of `/etc/ssh/authorized_keys` ([sshd](sshd.md)). It listens on
`eth0` by default; when the address is on another interface, change the line
to, for example, `sshd start 22 nic=eth2`. About a minute
after the reset:

```sh
ssh -o UserKnownHostsFile=~/.ssh/known_hosts.nos root@<server> version
```

nos has a host key of its own, not the Linux one `known_hosts` knows for the
address, hence a file of its own for it. To have one key under both, copy the
Linux one in before the first boot: `/etc/ssh/ssh_host_ed25519_key` to the
same path on the partition (sshd reads OpenSSH's format).

To stay in nos across reboots, make it the server's default: `GRUB_DEFAULT=nos`
in `/etc/default/grub`, then `update-grub`. Then a nos that does not come up
comes up again after every reset, and the way out is the hosting provider's
rescue system.

## From a workstation

`scripts/nos-deploy.py` does the above from the machine the image was built
on, over SSH to the server's Linux as root:

```sh
scripts/nos-deploy.py root@<server> install /dev/nvme0n1p4 --ssh-key ~/.ssh/id_ed25519.pub
scripts/nos-deploy.py root@<server>            # every time after: update
```

It copies the image there, checks its sha256 there, mounts it and runs the
`nos-install` inside it with `--boot-once`, reboots the server, waits for
nos's own sshd to answer on port 22 (`SSH-2.0-nos_sshd`, where OpenSSH
answered before), and logs in to check the kernel running is the image's.
`--no-boot` stops before the reboot, `--wait` gives nos longer than ten
minutes, and nos-install's options pass through.

## A disk of its own

`nos-install disk` makes a whole disk nos's -- what the installer ISO runs,
and what a provider's rescue system, a Linux booted from the network with
the server's disks idle, runs as well:

```sh
mount -o loop,ro nos-x86_64.squashfs /mnt
/mnt/nos-install disk /dev/disk/by-id/nvme-SAMSUNG_MZQL2960HCJR-00A07_S64FNE0R123456 \
    --ssh-key /root/.ssh/authorized_keys --root-size 10G
umount /mnt
```

The disk gets a GPT of nos's own:

| Partition | Size | |
|---|---|---|
| `BIOS boot` | 1 MiB, from 1 MiB | GRUB's core image, for a BIOS's boot |
| `EFI System` | 512 MiB, FAT32 | GRUB for UEFI at `\EFI\BOOT\BOOTX64.EFI`: the path firmware boots a disk by when it has no boot entry for it |
| `nos` | `--root-size`, 10G unless given; `all` for the rest of the disk | nos's root: an ext4 labelled `nos`, the image on it as `install` puts it there |
| `nos-data` | the rest, where it is 1 GiB or more | nothing on it -- its first and last MiB zeros: a VM's disk, by the GUID `disks` shows it with ([A device as a guest's disk](hypervisor.md#a-device-as-a-guests-disk)), or NBS's device (`nbs devices add`) |

GRUB goes on for BIOS and for UEFI both, where this Linux has both
(`grub-pc-bin`, `grub-efi-amd64-bin`; the one the machine boots by it must
have), so the disk boots whichever way the firmware is set, and the root's
`/boot/grub/grub.cfg` is the disk's own: what `42_nos` does in a server's
GRUB, with nothing else to fall back to -- it finds the root by its UUID,
takes `nos_cmdline` and `nos_next` from `/grubenv`, and the entries from the
image's `nos.cfg`, `nos` the default.

Under UEFI the firmware is then told to boot the disk: its entry for the
disk's `\EFI\BOOT\BOOTX64.EFI` -- one the firmware made by itself (AMI's
"UEFI OS"), or one `nos-install` makes, `nos` -- goes right after the
network's entries that lead the boot order, and nothing else moves. An
entry of the firmware's that is off -- which firmware passes over, even as
the next boot -- is turned on; where efibootmgr cannot turn it on (version
18, Ubuntu 24.04's and Debian 12's, turns on only the last entry it lists),
an entry of nos's own is made beside it, and that is the one used. A
provider's servers try the network first, for its rescue system, and that
stays so; what booted after it before -- the system the server came with,
on another disk -- boots after nos now, if nos does not come up.
`--keep-boot-order` leaves the order as it is. A BIOS has no order a running
system can set: its setup, or the provider's panel, puts the disk first.

Refused, before anything is written: a partition (`install` takes those);
a disk any of which is in use -- mounted, swap, held by md, LVM or the
device mapper; a disk nos does not read -- behind a RAID controller, on USB
(it would boot, and find no root); one too small for the root; and a disk
that holds anything -- a partition table, a filesystem, any byte that is not
zero in its first or last MiB -- unless `--wipe` says to erase it.
`--dry-run` checks all of that and says what it would write.
`nos-install disks` lists the disks here as an installer offers them.

`update`, `rollback`, `boot` and `status` then find the root of a disk of
nos's own by themselves, from any Linux booted on the machine -- the
rescue system, the installer's shell -- by its label and its grub.cfg (or
take it named), and change nothing of that Linux's GRUB. `boot` has the
firmware boot the disk next, once (UEFI's `BootNext`), the order as it was
after it; `boot --default` puts it first after the network's entries, for
good; `uninstall` has nothing to take out.

`--network-here` gives nos the networks this Linux has on every supported
NIC: static addresses or DHCP, the default route and the additional ones,
and its first DNS server (`resolv.conf`, or the servers systemd-resolved
asks) -- written to nos's `/etc/net.toml` in the PCI order nos names them.
A provider's rescue system is up on the server's own address, so its
network is the one nos needs on a network with no DHCP.

### From a provider's rescue system

A provider's rescue system -- a Linux booted from the network, the server's
disks idle, reached by SSH on the server's address (Selectel's: its panel's
boot template "Boot to Rescue") -- is the shortest way onto a server's
disk: the network and the firmware there are the server's own. One
command, as root there:

```sh
curl -fsSL https://nos-os.tech/install.sh | sh
```

`https://nos-os.tech/install.sh` runs `scripts/installer/install.sh` from
the newest published tag. That script fetches the matching system image and its
`SHA256SUMS`, checks the one against the other, mounts the image and runs
the dialog in it -- the ISO's ([From an ISO](#from-an-iso)), on the rescue
system's own terminal, with two differences:

- **The network** is offered as the rescue system has it -- the address its
  default route leaves by, the gateway, the DNS server (`nos-install
  network`) -- since a rescue system is up on the server's own address; or
  as a Linux on the disks has it, or as given. Nothing of the rescue
  system's own network is touched: the session came in by it.
- **The keys** root logs in with there (`/root/.ssh/authorized_keys`, its
  `ssh-ed25519` ones) are offered, beside the ISO's paste, URL and GitHub.

What the install runs and the rescue system lacks -- GRUB for BIOS and UEFI,
mkfs, `efibootmgr`, `whiptail` -- is installed first with apt-get on Debian
and Ubuntu (`grub-pc-bin`, `grub-efi-amd64-bin`, `whiptail`), or with pacman
on Arch (`grub`, `libnewt`). Elsewhere the missing packages are named, and
`nos-install` refuses what it cannot do without. Arguments after `sh -s --`
are `nos-install`'s, and there is no dialog:

```sh
curl -fsSL https://nos-os.tech/install.sh | sh -s -- disk /dev/disk/by-id/ata-INTEL_SSDSC2KB240G7_BTYS81950A94240AGN \
    --wipe --network-here --ssh-key /root/.ssh/authorized_keys --root-size 10G
```

`NOS_VERSION=v0.0.29` before `sh` takes that release's instead,
`NOS_RELEASE_URL` a directory holding an image and its `SHA256SUMS`
(https://, file://), and `NOS_NO_PACKAGES=1` installs nothing. By hand, the
same:

```sh
wget https://github.com/irqlevel/nos/releases/latest/download/nos-x86_64.squashfs
mount -o loop,ro nos-x86_64.squashfs /mnt
/mnt/nos-setup        # the dialog -- or nos-install disk with its arguments
umount /mnt
```

Then the provider's boot back to the disks -- Selectel's boot template to
what it was -- and a reboot: the firmware boots nos after its PXE, which no
longer sends the server to the rescue.

Selectel's "install from an image" runs an ISO in QEMU in that same rescue
system (its `qemu-iso`), over the server's disks: the installer ISO below
works so, but from inside a virtual machine, whose network is QEMU's and
whose firmware is QEMU's -- it can neither see the server's address nor set
the server's boot order. The installer says so, looks for the address on a
Linux already on the server's disks, and ends with the line to run in the
rescue system before the reboot:

```sh
curl -fsSL https://nos-os.tech/install.sh | sh -s -- boot --default
```

## Two disks for the system

The x86-64 installer can create a bootable software array and an
optional data array on two dedicated disks. Use two independent drives
visible to nos, with 512-byte logical sectors. Choose the root layout in the ISO or rescue dialog, or
preview it with the release's `nos-install` as root in rescue Linux.

```sh
/mnt/nos-install disk /dev/disk/by-id/DISK_A --raid1 /dev/disk/by-id/DISK_B \
    --root-size 10G --ssh-key /root/.ssh/authorized_keys --dry-run
```

Replace the two example IDs with the actual disk IDs. Check the names,
serials, contents and partitions. **Installation repartitions both whole
disks.** Remove `--dry-run` to install. If either disk has contents the
installer also requires `--wipe`. It refuses busy targets even with that
flag. Have a backup and a working rescue console before changing disks.

| Option | Usable space with `--root-size all` | Loss of one disk |
| --- | --- | --- |
| `--raid1 DISK_B` | The smaller disk after boot and MD space | A clean active survivor can boot and accept writes once synchronized |
| `--raid0 DISK_B` | Twice that space, equal stripes of 64 KiB | The root is lost. Restore a backup on a new array |

A fixed size is the usable size of the ext4 root, rounded up to an even
MiB for RAID0. By default any remaining `nos-data` partitions are
**independent and unprotected**. With `all`, unused space on a larger
disk stays unallocated.

To mirror the root and stripe the remaining common space, add
`--data-raid 0` to the preview above. Use `--data-raid 1` for a second
mirror. Leave at least 1 GiB per disk after the fixed root. The installer
writes the data array's UUID to `/etc/raid.conf`. It appears as an
**unformatted** `md1`. A disk loss destroys a striped data volume even
when `md0` is mirrored. Failure to assemble `md1` does not stop `md0`.

In an [answers file](../scripts/installer/answers.example) give `disk=`
and one of `raid1=` or `raid0=`, each a disk by ID. Optionally add
`data_raid=0` or `data_raid=1` for the data array. A repeat
unattended boot skips an existing nos RAID layout on either disk, even
a partial install. Inspect it in rescue before retrying.

Rescue Linux needs mdadm, kernel MD support, GRUB for BIOS and UEFI,
and the usual disk tools. Each disk has its own BIOS boot partition
and FAT ESP containing GRUB, the kernel and any microcode. Set BIOS
boot order to try both. UEFI gets both entries after PXE unless
`--keep-boot-order` was given. The two local boot trees share one ext4
root on Linux MD 1.2. New mirrors carry a classic internal write-intent
bitmap v4. The kernel still accepts earlier nos MD arrays without a
bitmap. Reshape, active bad-block lists, clustered or lockless bitmaps,
foreign layouts and conversion of experimental NOS1 disks are outside
this profile.

### RAID1 initialization

The dialog, `--raid1-init MODE` and the answer `raid1_init=MODE` select
the same policy for every new mirror. The default is `auto`. The ISO uses
mdadm 4.6. For `zero` in rescue Linux use mdadm 4.4 or newer. Unpatched
4.3 can hang when both zeroing processes finish together.

| Mode | Installation and first boot |
| --- | --- |
| `auto` | Check the queue limits and mdadm support. Try zeroing 64 MiB inside each new member. Use `zero` if both probes take under 50 ms each, otherwise use `background`. With `raidstrict=on` the fallback is `sync`. |
| `zero` | Have mdadm issue write zeroes across both data areas and wait for completion. This can take time even on an SSD. Use mdadm with `--write-zeroes` support, as on the ISO. |
| `background` | Install with the first disk as source. Add the second as a recovery target and let nos rebuild it after boot. Incompatible with `raidstrict=on`. |
| `sync` | Wait for Linux MD to finish copying before leaving the installer. |

During MD creation and synchronization the installer reports a quiet
operation after 30 seconds and every 30 seconds thereafter. The log shows
elapsed time, available progress from `/proc/mdstat` and the state and
wait channel of mdadm processes. These reports do not interrupt writes.
An operation can still be in the zeroing phase before MD lists an array.

**Until recovery finishes only the first disk has a complete copy.**
Check `raid status md0` and, for a second mirror, `raid status md1`.
Wait for `healthy` and an idle or completed job before testing a
disk loss, installing updates or relying on redundancy. Both ESPs
can start the kernel, but the incomplete member cannot supply a root
on its own. A clean stop saves the recovery offset on the target.
If booted in rescue, Linux MD can resume the same recovery.

The fast probe runs only on new partitions after confirming a disk
installation. It estimates performance without guaranteeing hardware
offload. A failed array creation stops installation. Background recovery
copies the full data area, including previously unused sectors. It can
expose old contents through raw reads of unformatted data volumes.
None of these modes securely erases an SSD.

### Operation and recovery

In nos, use `raid list` and `raid status md0` for the ID, level, sector
count, recovery progress and each role's disk, state and MD event count.
For RAID1 the bitmap line shows the chunk size and how many chunks have
outstanding writes. For example, `2/102400 marked` means that two chunks
may need comparison after a reset. A flush of both members clears these
marks. The count is a snapshot of the in-memory map. RAID0 has no bitmap.

When a dirty mirror needs comparison before mounting, nos reports progress
on the boot console without requiring `trace=vga`. Every two seconds of
work it shows the percentage, amount compared, average speed in MiB/s and
estimated time left. Each range counts once even though both disks are
read. The total covers only the marked ranges from either member, including
a short last chunk. With the bitmap disabled the total is the entire volume.
A read error or mismatch reports the starting sector of the failed read.

RAID1 retries a failed read on the peer. It records a failure on the
survivor before acknowledging further writes. For asynchronous member
I/O the deadline is ten seconds including submission. Commands in one
RAID1 batch share that deadline. After a timeout, all buffers still
accessible to the controller stay reserved until it is safe to release
them, possibly for the rest of the boot. The disk stays
out of service until reboot. Synchronous drivers and synchronous cache
flushes still depend on the driver's timeout. RAID0 stops on any error.

On RAID1 the `direct` line reports how many single requests went straight
from the submitting task to the members and how many also completed on
the caller's path. Counts are cumulative since assembly. To compare with
the worker path use `raid direct md0 off` and restore with `raid direct md0 on`.
This is a runtime setting. It does not change MD metadata. After a DMA
timeout or if the direct buffer could not be allocated, the line says
`unavailable`. The usual worker path still serves eligible requests.

For a root that must have both members in sync at boot, include
`raidstrict=on` in `--cmdline`. This is a startup policy. A failure at
runtime can still leave a writable degraded mirror.

Keep an absent disk offline. A clean disk alone cannot tell whether its
peer was run separately. Never let both halves accept independent writes.
A stale disk explicitly excluded by a newer clean survivor stays excluded
until rebuilt. After an unclean shutdown nos checks both bitmap
headers and compares the union of the marked chunks on a matching
dirty pair. Older mirrors without bitmaps require a full comparison.
A dirty single member, conflicting histories or mismatched data require
rescue. Boot recovery may leave only a local ramfs shell. Do not select
a source by disk order or force assembly.

Use `raid check md0` to compare both copies online. A mismatch stops I/O
for manual recovery. With one verified source and its excluded peer,
`raid rebuild md0` overwrites the excluded member in the background.
It takes concurrent writes but serves no reads until the copy is complete.
After a clean halt both members can resume from a matching checkpoint.
An unclean interruption with an identifiable recovery target restarts
the copy at zero. Monitor with `raid status md0`.

### Data arrays in nos

`md0` is reserved for boot. To attach an existing data array, use
`raid assemble md1 UUID`, with 32 hex digits and no separators. To
repeat this at startup, put `md1 UUID` on its own line in
`/etc/raid.conf` on a verified writable RAID root. Names run through
`md7`. Append `recover` to allow a recovering pair while still requiring
both disks. The installer uses this for an unfinished data mirror.
Append `degraded` to permit an eligible single mirror member or a
recovering pair. The file is limited to 512 bytes.

For example, on **empty dedicated Linux RAID GPT partitions** of equal
size on separate disks, `raid create md2 raid1 vdc1 vdd1 confirm`
starts an MD 1.2 mirror with an internal bitmap and a background
copy from vdc1 to vdd1. Use `raid0` for a stripe.
Creation overwrites metadata and can overwrite all contents. Signature
checks cannot detect arbitrary data. Record the UUID for the next boot.

For a data mirror with a failing member, first verify which disk holds
the good copy. The following example detaches vdd1 and overwrites vde1.

```text
raid fail md2 vdd1
raid remove md2 vdd1
raid add md2 vde1 confirm
raid status md2
```

Skip `fail` for an already excluded member. If the disk cannot record
its removal, disconnect it before rebooting. A missing slot needs only
`add`. This procedure copies the MD data area. For replacement of an
entire boot disk, including GRUB and the ESP, use rescue Linux.

### Installing a complete release inside nos

On a new x86-64 installation or QCOW2, run `bootctl status` and
`bootctl list`. The loader must support version selection, the root must
be writable ext4, and a RAID1 or RAID0 boot pair must be healthy and idle.
The original installation is called `factory`. An older loader or kernel
without this protocol needs an initial upgrade of the boot configuration.
Keep console access for recovery. A reset before the watchdog starts may
need help from outside.

Obtain the SHA-256 of `nos-x86_64.squashfs` from a trusted copy of
`SHA256SUMS`. An attacker who controls both files can change both.
Use the nos shell, either locally or over SSH. Check each reply before
continuing. The SSH exit status alone is not sufficient.

```sh
wget https://github.com/irqlevel/nos/releases/download/<tag>/nos-x86_64.squashfs /update.sq
bootctl install /update.sq <64-hex-digit-sha256>
bootctl list
rm /update.sq
```

Use the ID printed after a successful install. Two builds with one tag
get distinct IDs. The installer holds the input against writes, checks
the image digest and extracts a bounded set of files. It checks each
module against the candidate kernel's ABI, allowing an ABI change across
a complete upgrade. It syncs and reads back the files, then publishes
the manifest last. The default and the live module paths stay unchanged.

| Installed path | Content |
| --- | --- |
| `/boot/kernel64.<id>.elf` | Bootable x86-64 kernel |
| `/boot/nos/<id>.manifest` | Complete version record |
| `/lib/modules/<id>/*.ko` | Modules for this release |
| `/lib/nos/<id>/` | VERSION, hvboot, CLOUDHV.fd, licenses and optional panel metadata |

Drain VMs before rebooting. On one disk GRUB reads the chosen kernel
from ext4. On an array, `try` copies it to an inactive slot on each ESP
and verifies both. The ESP that started nos gets the one-shot flag.
The firmware's boot order stays unchanged. GRUB consumes the flag and
checks the result before attempting the trial.

```sh
bootctl try <id>
reboot
```

Reconnect promptly. Check `trial=true`, the release ID, the network,
storage and services. On RAID, include `raid status md0`. Run
`bootctl commit` **within 120 seconds of the trial boot starting**.

```sh
version
bootctl status
cat /VERSION
lsmod
bootctl commit
bootctl status
```

Rebooting without confirmation returns to the permanent selection. If
the deadline expires, the kernel panics and resets ten seconds later.
`bootctl cancel` clears an armed attempt. `bootctl rollback` selects the
preceding confirmed system for the next reboot. `bootctl factory` clears
the slot selections and returns to the original installation on reboot.
The running, previous, staged and selected versions are protected from
`bootctl remove <id>`. Leave enough space for both the download and
the extracted files. Older versions can be tried again by ID.

The running release determines `/VERSION`, module lookup and the paths
to hvboot and CloudHv before the first boot script. Configuration under
`/etc`, host keys, logs and VM data stay shared. A rollback does not
undo configuration or data changes. The update also leaves GRUB, firmware,
microcode and the original kernel in place.

### Kernel updates over SSH

On an x86-64 RAID1 or RAID0 system, `bootctl status` shows the running
kernel and the selections on both EFI System Partitions (ESPs). The
boot ESP has a `(boot)` marker. The installer kernel is `x`. Each ESP
has two 48 MiB files, `a` and `b`, for kernel updates. The GRUB menu
retains an independent entry for the original installer kernel.

Older RAID installations without the reserved slots need one
[update in rescue Linux](#boot-disk-maintenance)
using the new image **and its nos-install**. Run `update` on the healthy
assembled root array. This also installs the new GRUB entries and allocates
the files on both ESPs. The image advertises `bootctl=1` in `/VERSION`.
Keep additional kernel options to 66 bytes or less and leave `bootctl=` and `nosver=`
to the installer. With longer options the installer warns and retains
the original boot path. A full system update, rollback or boot disk
replacement selects the installer kernel again.

Kernel-only staging is available from the original RAID system.
Use `bootctl install` when running a versioned release.
Build the x86-64 kernel with `make nocheck` or `make image`. Use the
resulting `kernel64.elf` unchanged. The system image also carries a
smaller, stripped and stamped copy in `/boot/kernel64.elf`. Only install
trusted builds. The SHA-256 footer detects corruption and identifies the
module ABI. It provides no publisher authentication. Changes to the
module ABI or updates to the installed modules require a system image
update. The kernel-only path leaves `/VERSION`, modules and data alone.

With a healthy idle pair, copy the file to a fresh path on the root
filesystem. Run the following commands individually, checking each
exit code and reply before proceeding. A refused `bootctl` command
returns 1 over SSH. Older kernels may return 0 even on refusal.

```sh
ssh root@HOST 'bootctl status'
scp kernel64.elf root@HOST:/candidate.elf
ssh root@HOST 'bootctl stage /candidate.elf'
ssh root@HOST 'bootctl try'
ssh root@HOST reboot
```

Staging checks the ELF, Multiboot2 header, size, ABI and digest. It writes
the inactive slot on each ESP, flushes both and reads both back. Reusing
a slot discards any rollback point in it. The permanent selection stays
in place. `try` verifies both copies again and arms only the ESP that
booted the machine. Keep the firmware disk order unchanged. GRUB clears
and reads back that flag before trying the candidate once.

Reconnect promptly. Check `trial=true`, the version, the network and
the host's services. **Commit within 120 seconds of the start of the
trial boot**, including the time taken to reach SSH.

```sh
ssh root@HOST 'bootctl status'
ssh root@HOST version
ssh root@HOST 'raid status md0'
ssh root@HOST 'bootctl commit'
ssh root@HOST 'bootctl status'
ssh root@HOST 'rm /candidate.elf'
```

A successful commit verifies the running trial's slot on both ESPs,
selects it on both and releases the deadman timer. Leave the timer
armed until commit. If SSH never comes up, the timer triggers a panic
and a reset ten seconds later. GRUB then uses the permanent selection.
After an unclean reset RAID1 compares outstanding writes before SSH
returns. This covers the whole root on older mirrors without a bitmap. A hang before timer initialization or a stopped CPU can still
require an external reset. Keep console or rescue access available.

- `bootctl cancel` clears the staged selection and any armed trial.
  A running trial still needs a reboot to leave it.
- `bootctl rollback` selects the preceding kernel for the next boot.
- `bootctl factory` selects the installed generation's original kernel
  on both disks and clears the slot history. Use it if a power cut
  left two valid selectors that disagree. Corrupt metadata or a failed
  disk requires rescue. Repair the disk before attempting further updates.

### Boot disk maintenance

For disk replacement, older layouts or an offline reinstall of the factory
system, shut down nos and use rescue Linux. Inspect both
members with `mdadm --examine` and check `/proc/mdstat`. Use the MD
device Linux assembled, or explicitly assemble the verified members of
one healthy array. Names below are examples. Never mount or run a
filesystem repair on an individual member.

```sh
mdadm --assemble /dev/md127 /dev/disk/by-id/DISK_A-part3 /dev/disk/by-id/DISK_B-part3
/mnt/nos-install status /dev/md127
```

On a mirror with a bitmap, use a release advertising `raid_bitmap=1`
in `/VERSION`. For a healthy, unmounted array, `update /dev/md127` and
`rollback /dev/md127` update both boot trees. The kernel checks the
generation on the root before replaying the journal. During publication
the installer keeps a previous GRUB entry and a matching copy of the
system libraries and version. If an update is interrupted, the previous
kernel can use them with the root mounted read-only. This requires a
kernel with generation fallback support and an intact boot tree. The
copy does not include user data. Complete the update from a known good
RAID-capable image in rescue. The one-shot `nos-next` entry is unavailable on RAID.
Use `boot /dev/md127 --default` for the firmware order. Stop the array
cleanly with `mdadm --stop /dev/md127` before rebooting.

For a failed RAID1 disk, first verify the authoritative survivor, take
the failed disk out of service and assemble only the survivor in Linux.
With the resulting degraded mirror unmounted, preview replacement.

```sh
/mnt/nos-install replace /dev/md127 --new-disk /dev/disk/by-id/NEW_DISK --dry-run
```

Review the source and target. Removing `--dry-run` erases the entire
replacement disk, also requiring `--wipe` if it holds data. The command
waits for Linux MD to rebuild, checks ext4 and installs the replacement's
bootloader. A data array needs separate recovery. The replacement's
fourth partition is blank. Rebuild a data mirror from its survivor or
restore a stripe from backup. After an interruption check `/proc/mdstat` and let Linux
finish recovery before updating boot files. Verify both boot paths and
stop MD cleanly. RAID1 provides no history of deleted or overwritten files.

## From an ISO

Many providers install a dedicated server from an ISO: mounted through the
server's BMC as a virtual CD (IPMI, iDRAC, iLO), or from their panel, and
seen on its console (KVM). `nos-installer-x86_64.iso` is that for nos: a
small Linux that runs from memory -- Alpine, of one pinned release --
carrying the system image as it was built, which it pours with that
image's `nos-install disk`. It boots by BIOS or UEFI; its menu:

| Entry | |
|---|---|
| Install nos | the dialog on the screen; the kernel's lines on the first serial port as well |
| ... on ttyS0, ... on ttyS1 | the dialog on a serial port: an IPMI Serial over LAN is often the second |
| Try nos | the image's own kernel, booted from the ISO with no root: nothing mounted, nothing written, and the screen says which disks and network cards nos finds -- whether this machine is one nos runs on, before anything is erased |

The dialog asks which disk or pair -- every one Linux sees, each said with its
model, serial and size, what it holds and whether nos can read it -- how big
nos's root is to be, the network, the keys sshd is to let in (pasted, or
fetched by URL or as a GitHub user's `https://github.com/<user>.keys`, their
fingerprints shown), whether to prepare nosctl access, install the management panel and enable NBS. Then what
`nos-install disk --dry-run` would write, and the disk's name typed to erase
it. When it is done: take the ISO out of the virtual media and reboot --
under UEFI the firmware is told to boot the
disk (above).

The network first offers what a Linux already on the server's disks is set
up with -- the system the server came with knows its address on a network
with no DHCP: netplan, ifupdown, NetworkManager, systemd-networkd or ifcfg,
each root mounted read-only, its journal not replayed. Else a static
address, given: the gateway offered is the network's first address, where
most networks have it, and the DNS server the first of the gateway,
1.1.1.1 and 8.8.8.8 that answers from it; the installer then tries the
gateway. DHCP is said for what it is -- nos asks for its address at every
boot, and on a network with no DHCP server it boots unreachable. In a
virtual machine nothing is tried: what answers there is QEMU's.

Every release carries one, made of the release's system image and tried
before it is published (`.github/workflows/release.yml`); the newest is
always at the same link, for a provider's "install from ISO by URL":

```sh
wget https://github.com/irqlevel/nos/releases/latest/download/nos-installer-x86_64.iso
wget https://github.com/irqlevel/nos/releases/latest/download/SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
```

Or built from the tree with Docker:

```sh
scripts/installer/build.sh                      # nos-installer-x86_64.iso, of nos-x86_64.squashfs
scripts/installer/build.sh --answers answers    # one that asks nothing
```

An ISO built with answers ([`answers.example`](../scripts/installer/answers.example))
installs with no questions, as a fleet's is: the disk by its
`/dev/disk/by-id` name, `wipe=yes`, the root's size, the keys or their URLs,
a static address, netconsole, kernel parameters, optional [nosctl access](#a-host-for-nosctl), panel and storage services,
and what to do after --
`poweroff` unless told, `reboot` (the virtual CD ejected first where the BMC
lets it be), or stay. What it does goes to the screen and, at the level
every console shows, to the kernel log: a `netconsole=` given to the
installer's kernel (`e` in its menu) carries it off a machine nobody
watches. A word `nos.KEY=VALUE` on that command line answers one question,
and wins over the file. Booted again on a disk that has the image on it as
it would put it there, it installs nothing -- so a firmware that boots the
ISO before the disk does not erase what it just made.

It carries Intel's microcode, a file a CPU as Debian's package has them
(split out of Alpine's `intel-ucode` with `iucode_tool`), so a disk it makes
has the machine's CPU's at `/boot/ucode` as an install from the server's
own Linux would; and the random pool's first seed is the installer's own
`/dev/urandom`, which Linux seeds where nos's jitter finds nothing.

The installer lists its packages in `/etc/nos-installer/packages` and at
the root of the ISO in `nos-installer-packages.txt`. Alpine publishes the
sources for its packages. The ISO also includes the verified mdadm source
archive and its build script under `/sources`.

## Updating, and going back

```sh
mount -o loop,ro nos-x86_64.squashfs /mnt
/mnt/nos-install update --reboot
```

`update` finds the partition through `42_nos` and puts the new kernel,
modules, hvboot, CloudHv, licenses and `nos.cfg` there; the old kernel, modules,
hvboot, CloudHv, licenses and `/VERSION` go to `.prev` together, and the microcode is taken again from the server's
`/lib/firmware`. `/etc` -- `rc`, the keys, the host key -- and everything
else on the partition stay. The kernel parameters stay too, unless
`--udpshell`, `--netconsole` or `--cmdline` is given: then those replace them
all (`--cmdline ""` clears them). So does `/etc/net.toml`, unless `--ip`,
`--gw`, `--dns`, `--dhcp` or `--network-here` is given; an install from
before the file gets one written from its kernel parameters' `ip=`, `gw=`,
`dns=` and `dhcp=` ([The network](#the-network)). A kernel and its modules are only ever
replaced together, since a kernel refuses a module built against another
kernel interface. `/lib/modules` is the image's: a module of your own goes
somewhere else.

`nos-install rollback` swaps the current kernel, modules, hvboot, CloudHv,
licenses and `/VERSION` with the `.prev` ones -- back to an image older
than hvboot, CloudHv or the licenses, none of that. `nos-install status` says what is installed and what was,
the interfaces' settings, the kernel parameters, the microcode's revision and whether a boot is armed. `nos-install uninstall`
takes `42_nos` out and nos out of the menu, and leaves the partition alone.

From inside a running nos, without Linux, a kernel can be tried before it
replaces the running one, as [Real hardware](real-hardware.md#updating-the-kernel-from-inside-nos)
describes -- here into `/boot`:

```sh
wget https://github.com/irqlevel/nos/releases/download/<tag>/nos-x86_64.squashfs /system.sq
sha256 /system.sq
# Check the result against SHA256SUMS before extracting.
image extract /system.sq /boot/kernel64.elf /boot/kernel64.elf.next
grubenv /grubenv nos_next=nos-next
reboot
```

That boots the `nos (next)` entry once. It brings no modules: the ones in
`/lib/modules` are the running kernel's, and the new one refuses them if
their kernel interface differs. A current installation can instead
[install a complete release inside nos](#installing-a-complete-release-inside-nos).

## The network

nos's network is `/etc/net.toml` on its root. `nos-install` writes it --
`install` and `disk` whatever they are given, `update` when given `--ip`,
`--gw`, `--dns`, `--dhcp` or `--network-here` -- and nos reads it at every
boot, once the root is mounted and before anything goes out: DHCP, the
netconsole, sshd. The original form is eth0's static address, gateway and
resolver:

```toml
ip = "203.0.113.5/24"
gw = "203.0.113.1"
dns = "203.0.113.53"
```

or `dhcp = true`, which is also what a file without `ip` means. `dhcp =
false` without an `ip` leaves eth0 with no address until nos's `dhcp`
command is run. `--ip`, `--gw` and `--dhcp` keep this one-interface form.

Every supported NIC can have its own static address or DHCP client. Names
are nos's, in PCI order (`02:00.0` is `eth0`, `02:00.1` is `eth1`); the
Linux interface's name is not carried over. `default` names the interface
of the default route, and `route_ethN` keeps additional routes through an
interface, longest prefix first. For example, a host with DHCP inside and a
static public address outside:

```toml
dhcp_eth0 = true

ip_eth1 = "94.126.205.237/31"
gw_eth1 = "94.126.205.236"
default = "eth1"
dns = "77.88.8.8"

route_eth0 = ["10.0.0.0/8 via 10.0.0.1", "172.16.0.0/12 via 10.0.0.1",
              "192.168.0.0/16 via 10.0.0.1"]
```

A static default interface needs `gw_ethN`; a DHCP one takes the router its
lease gives it. Static subnets on different interfaces may not overlap. The
old keys remain equivalent to `ip_eth0`, `gw_eth0` and `dhcp_eth0` (except
that an empty file retains the original DHCP-on-eth0 behaviour).
Only the default interface supplies DNS through DHCP. Set `dns` explicitly
if the management network uses a static address and needs a resolver.
For private DHCP on a secondary link, set `dhcp_eth1 = "private"`
with the intended interface number. The DHCP client then requires a
private IPv4 subnet with room for peers at boot and on every renewal.
This mode is invalid on the default interface. Ordinary DHCP uses
`dhcp_eth1 = true`. Older kernels that only accept boolean DHCP values
will reject the whole file, so review it before rolling back.
After installation, [setup ip](deploy.md#management-and-private-addresses)
can configure an unused private port on each host over SSH.

`--network-here` maps each supported Linux NIC to nos's PCI order, keeps
whether its address came by DHCP (`proto dhcp` routes) or is static, the
default route, every non-default route with a gateway, and the first DNS
server. A multi-interface install starts sshd on the default interface, so
an outside address on `eth1` does not need its cable moved. `nos-install
network` says the default interface's settings for the dialog; `nos-install
network --toml` prints the whole file it would write. A multi-interface
update is refused when a kernel kept for rollback does not understand the
form, rather than leave that rollback unreachable.

Edited from inside nos (`edit /etc/net.toml`, over SSH), the file is taken
at the next boot. `net` says every interface's settings, the default route
and the additional routes.

The file is taken whole or not at all. An unknown or repeated key, a bad
address, prefix, gateway or route, `dhcp = true` beside an address, or a
default interface with no address or DHCP: each is refused, the boot says
which and on which line, and the kernel command line's `ip=`, `gw=`, `dns=`
and `dhcp=` are taken in its place -- `nos.cfg`'s own `dhcp=auto dns=on`,
DHCP on eth0, on an installed server. So `nos-install` checks what it
writes by the same rules and refuses what nos would, before it writes
anything.

The command line's words remain the fallback for a root with no
`/etc/net.toml`, and configure eth0 alone
([Kernel parameters](kernel-parameters.md#networking)). An install from
before the file had its network as `ip= gw= dns=` in the grubenv's
`nos_cmdline`; `update` writes the file from them, and keeps the words
while any kernel on the partition lacks `/etc/net.toml` in its image -- the
next update drops them.

## What goes where

On the partition, which is nos's root:

| Path | From | |
|---|---|---|
| `/boot/kernel64.elf`, `.prev` | the image | the kernel GRUB boots, and the one before it |
| `/boot/kernel64.elf.next` | you, from inside nos | a kernel tried once |
| `/boot/grub/nos.cfg` | the image | the entries `nos` and `nos-next` |
| `/lib/modules/`, `/lib/modules.prev/` | the image | the kernel's modules, and the ones before them |
| `/lib/hvboot`, `.prev` | the image | the loader of a guest's own kernel, and the one before it |
| `/lib/CLOUDHV.fd`, `.prev` | the image | the CloudHv UEFI guest firmware, and the one before it |
| `/lib/licenses/`, `/lib/licenses.prev/` | the image | the licenses of the code the kernel, its modules and the firmware carry, and the ones before them |
| `/lib/panel/bundle`, `/lib/panel.prev` | the image, when released with a panel | the panel's bundle: its URL and SHA-256, which `api panel create` fetches it by |
| `/VERSION`, `.prev` | the image | what is installed, and what was |
| `/boot/ucode` | the server's `/lib/firmware/intel-ucode`, at every install and update | this CPU's microcode, which nos loads on every CPU as it boots ([Boot](boot.md#x86-64-the-application-processors)) |
| `/grubenv` | nos-install | `nos_cmdline`, this machine's kernel parameters; `nos_next`, the one-shot flag |
| `/etc/net.toml` | nos-install (`--ip`, `--gw`, `--dns`, `--dhcp`, `--network-here`; DHCP where none is given) | every interface's settings, read at every boot ([The network](#the-network)) |
| `/etc/rc` | the image, the first time | the boot script: the machine's after that (`rc` edits it) |
| `/etc/ssh/authorized_keys` | `--ssh-key` | the keys sshd lets in (`sshd allow` adds one from inside) |
| `/etc/ssh/ssh_host_ed25519_key` | sshd, at its first start | nos's host key |
| `/etc/api/` | `--api`, `--panel`, and the host API at its first start | `panel.pass`, root's password's hash for the panel; the host API's key, its clients, api.toml ([The host API](api.md#the-folder)) |
| `/etc/ipc/` | `--cluster` or `--nbs`, and ipcnet at its first start | `hosts.toml`: this host's name, cluster id and interface, then its peers; its key and certificate ([ipcnet](ipc.md#between-hosts-ipcnet)) |

On the server's Linux there is one file, `/etc/grub.d/42_nos`, which holds
the partition's UUID and nothing else of the machine's. It is run by
`update-grub` like the rest of `/etc/grub.d`, and at every boot it loads
`nos_next` and `nos_cmdline` from the partition's `/grubenv` -- only those --
and the entries from the partition's `/boot/grub/nos.cfg`. A new image brings
new entries without `update-grub`.

An entry of the server's own with the id `nos` or `nos-next` -- a hand-made
one in `/etc/grub.d/40_custom`, as on the boxes set up before this -- comes
first in `grub.cfg` and would be the one booted; `nos-install` says so when
it finds one. So does an `/etc/rc` that loads a module from outside
`/lib/modules`: after an update that module is of another build.

## Limits

- x86-64 only. The arm64 kernel runs on QEMU `virt`; there is no arm64
  server to pour it onto.
- One partition per server: `42_nos` names one. Installing onto another moves
  the entry to it.
- nos makes no symlinks or device files on its root, and leaves out of its
  tree the ones another system made there ([Filesystems](filesystems.md)).
- A server whose disks or network card nos has no driver for is not one this
  works on: see the first section.
- Dedicated disks have 512-byte logical sectors. A two-disk installation
  uses the [RAID layout](#two-disks-for-the-system). The BIOS boot order
  is set in firmware.
- The installer's dialog takes keys, not a password: nos's sshd lets in
  ssh-ed25519 keys alone.

`tests/image-test.py` is the test of all of this: it pours the image onto
a partition with `nos-install` under Linux, boots the disk through a GRUB
standing in for a server's, logs in with the key it gave, checks that no UDP
shell answers and that the next boot is the server's own, then updates,
rolls back and uninstalls; and it makes a whole disk nos's own and boots it
under SeaBIOS and OVMF. `tests/installer-test.py` boots the installer ISO,
built with answers, and installs with it ([Testing](testing.md)).
