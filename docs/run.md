# Run

How to boot what [Build](build.md) produced: in QEMU on x86-64 and arm64, and
on Google Cloud. Boot-time options are listed in
[Kernel parameters](kernel-parameters.md); for the two bare-metal machines
see [Real hardware](real-hardware.md).

## Release disks

Use a copy or add `-snapshot` for a disposable run. Both QCOW2 disks
have an ext4 root labelled `nos`, their kernel in `/boot` and modules
in `/lib/modules`. Verify the downloads against `SHA256SUMS`.

The same x86-64 QCOW2 boots with BIOS or UEFI. For BIOS, use a virtio disk.

```sh
qemu-system-x86_64 -cpu max -smp 4 -m 1536 -nographic \
    -drive file=nos-x86_64.qcow2,format=qcow2,if=virtio
```

For UEFI, leave Secure Boot off. With the Debian or Ubuntu `ovmf` package,
give each VM its own writable copy of the matching variables template.
Copy it once when creating the VM and reuse it across reboots. OVMF can
find `\EFI\BOOT\BOOTX64.EFI` on the EFI System Partition without a saved
nos boot entry.

```sh
cp -n /usr/share/OVMF/OVMF_VARS_4M.fd nos-vars.fd
qemu-system-x86_64 -machine q35 -cpu max -smp 4 -m 1536 -nographic \
    -drive if=pflash,unit=0,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
    -drive if=pflash,unit=1,format=raw,file=nos-vars.fd \
    -drive file=nos-x86_64.qcow2,format=qcow2,if=virtio
```

For ARM64, install the `u-boot-qemu` package on Debian or Ubuntu.
Use QEMU virt with GICv3. U-Boot reads the disk's extlinux configuration.
The kernel uses virtio-mmio for this disk. Keep it first in the firmware's
boot order.

```sh
qemu-system-aarch64 -machine virt,gic-version=3 -cpu cortex-a72 -smp 4 -m 1536 \
    -bios /usr/lib/u-boot/qemu_arm64/u-boot.bin -nographic \
    -global virtio-mmio.force-legacy=false \
    -drive file=nos-arm64.qcow2,format=qcow2,if=none,id=os \
    -device virtio-blk-device,drive=os
```

For a direct `-kernel` boot, the flat Image is also in the release
[SquashFS](install.md#release-files). Local build names below are
unchanged.

## QEMU, x86-64

Give the ISO boot 1 GiB of RAM: QEMU's default 128 MiB is not enough for
the boot-time memory allocator self-test.

With KVM (Linux):

```sh
qemu-system-x86_64 -enable-kvm -smp 8 -m 1G -cdrom nos.iso -serial file:nos.log \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04
```

Without KVM (macOS with TCG):

```sh
qemu-system-x86_64 -smp 2 -m 1G -cdrom nos.iso -serial file:nos.log -s -vga std
```

The repository scripts wrap the common cases (serial console goes to `nos.log`):

```sh
./scripts/qemu.sh        # ISO boot, 2 CPUs, 1 GiB, virtio-net, GDB stub on :1234
./scripts/qemu-disk.sh   # disk boot with virtio-blk/scsi/nvme/net/rng attached
./scripts/run.sh         # Linux/KVM, all host CPUs, 1 GiB, isa-debug-exit device
./tests/smoke-test.sh  # headless boot smoke test, gate on its exit code
```

### UEFI boot (OVMF)

OVMF instead of the legacy BIOS — see
[Firmware: BIOS and UEFI](build.md#firmware-bios-and-uefi). There is no EGA text mode
under UEFI, so GRUB hands the kernel a pixel framebuffer and the screen is
drawn with the 8x16 font console; the PS/2 keyboard is emulated by QEMU, so
the shell is usable on screen as well as on serial (on a real UEFI laptop it
would come from the xHCI USB keyboard instead):

```sh
cp /usr/share/OVMF/OVMF_VARS_4M.fd /tmp/ovmf_vars.fd
qemu-system-x86_64 -smp 2 -m 1G -cdrom nos.iso -serial file:nos.log \
    -drive if=pflash,format=raw,unit=0,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
    -drive if=pflash,format=raw,unit=1,file=/tmp/ovmf_vars.fd
```

### Disk image

Boot from the disk image (with virtio-blk):

```sh
./scripts/qemu-disk.sh
```

Its ext4 partition is the root filesystem, mounted read-write, so files
written from the shell are there on the next boot. To give an ISO boot the
same persistence, attach a root image made with `scripts/mkrootfs.sh` as a
raw disk; `root=auto` finds it by its label (see
[Filesystems](filesystems.md)).

## QEMU, arm64

QEMU `virt` board, HVF-accelerated on Apple Silicon (`NOS_TCG=1` forces TCG;
HVF is about 4x faster). virtio-mmio blk/net/rng are attached, serial goes to
`nos-arm64.log`. The UDP shell is off, as in every shipped configuration;
`NOS_UDPSHELL=9000` turns it on and it is forwarded on `:9000`:

```sh
./scripts/qemu-arm64.sh
./tests/smoke-arm64.sh              # boot smoke test (SMOKE_HVF=1 for HVF)
NOS_UDPSHELL=9000 ./scripts/qemu-arm64.sh
python3 scripts/udpsh.py 127.0.0.1    # remote shell over UDP
```

## Google Cloud

Deploy `nos.qcow2` (from `./scripts/build-disk.sh`) to Google Cloud Compute
Engine. Select **Skip OS adaptation** when importing the image — the kernel
already has the necessary drivers and no guest agent:

```sh
# Upload disk image to a GCS bucket
gcloud storage cp nos.qcow2 gs://YOUR_BUCKET/nos.qcow2

# Create a Compute Engine image from the disk (skip OS adaptation)
gcloud compute images create nos-image \
    --source-uri=gs://YOUR_BUCKET/nos.qcow2

# Launch a VM (serial console recommended)
gcloud compute instances create nos-vm \
    --image=nos-image \
    --machine-type=e2-small \
    --metadata=serial-port-enable=true

# Connect via serial console
gcloud compute connect-to-serial-port nos-vm
```
