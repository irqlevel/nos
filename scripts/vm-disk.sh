#!/bin/bash
# Linux, after make nocheck for the selected architecture. Use a private
# staging directory and an ordinary file throughout, without loop mounts.
set -euo pipefail
cd "$(dirname "$0")/.."
arch=${1:-x86_64}
size=${SIZE_MB:-1024}
[[ "$size" =~ ^[0-9]+$ && "$size" -ge 128 ]] || exit 2
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
disk=$work/disk.raw
tree=$work/root
mkdir -p "$tree"/{etc,boot,lib/modules,lib/licenses}
case "$arch" in
    x86_64)
        output=nos.qcow2
        if [ -d /rootfs ]; then cp -r /rootfs/. "$tree/"; fi
        cp bin/kernel64.elf "$tree/boot/"
        mkdir -p "$tree/boot/grub"
        cp build/grub-disk.cfg "$tree/boot/grub/grub.cfg"
        cp build/image/{nos,choose}.cfg "$tree/boot/grub/"
        cp -r /usr/lib/grub/{i386-pc,x86_64-efi} "$tree/boot/grub/"
        ;;
    aarch64)
        output=nos-arm64.qcow2
        cp nos-arm64.img bin/kernel-arm64.elf "$tree/boot/"
        mkdir -p "$tree/boot/extlinux"
        cat > "$tree/boot/extlinux/extlinux.conf" <<'EOF'
default nos
timeout 1
label nos
  linux /boot/nos-arm64.img
  append root=auto console=serial dhcp=auto dns=on
EOF
        ;;
    *) echo "expected x86_64 or aarch64" >&2; exit 2 ;;
esac
mkdir -p "$tree/etc/setup" "$tree/lib/setup"
cp build/image/setup/* "$tree/lib/setup/"
if [ ! -e "$tree/etc/net.toml" ]; then
    printf 'dhcp_eth0 = true\n' > "$tree/etc/net.toml"
fi
cp -n out/"$arch"/modules/*.ko "$tree/lib/modules/"
cp src/crates/base/crypto/cryptogams/LICENSE "$tree/lib/licenses/CRYPTOGAMS"
for nic in mlx4 mlx5; do
    cp "src/crates/drivers/net/$nic/LICENSE" "$tree/lib/licenses/$nic-LICENSE"
    cp "src/crates/drivers/net/$nic/NOTICE" "$tree/lib/licenses/$nic-NOTICE"
done
cp build/image/CLOUDHV.license "$tree/lib/licenses/CLOUDHV"

truncate -s "${size}M" "$disk"
if [ "$arch" = x86_64 ]; then
    # 512-byte sectors. Leave the backup GPT and round ext4 down to 4 KiB.
    bios=2048
    esp=4096
    root=$((esp + 64 * 2048))
    blocks=$(((size * 2048 - root - 33) / 8))
    sfdisk --no-reread --no-tell-kernel "$disk" <<EOF
label: gpt
start=$bios, size=2048, type=21686148-6449-6E6F-744E-656564454649, name="BIOS boot"
start=$esp, size=131072, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name="EFI System"
start=$root, size=$((blocks * 8)), type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="nos"
EOF
else
    parted -s "$disk" mklabel msdos
    parted -s "$disk" mkpart primary ext4 1MiB 100%
    parted -s "$disk" set 1 boot on
    root=2048
    blocks=$(((size - 1) * 256))
fi
offset=$((root * 512))
features=none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,64bit,flex_bg,sparse_super,large_file,huge_file,dir_nlink,extra_isize,metadata_csum
mkfs.ext4 -q -F -L nos -b 4096 -O "$features" -E offset="$offset",lazy_itable_init=0,lazy_journal_init=0 \
    -d "$tree" "$disk" "$blocks"
if [ "$arch" = x86_64 ]; then
    uuid=$(blkid -p -O "$offset" -s UUID -o value "$disk")
    [[ "$uuid" =~ ^[0-9a-f-]{36}$ ]]
    cat > "$work/early.cfg" <<EOF
search --no-floppy --fs-uuid --set=root $uuid
set prefix=(\$root)/boot/grub
set disk_uuid=$uuid
export disk_uuid
EOF
    common=(-c "$work/early.cfg" -p /boot/grub part_gpt ext2 search search_fs_uuid normal multiboot2 serial terminal)
    grub-mkimage -O i386-pc -o "$work/core.img" "${common[@]}" biosdisk
    # grub-mkimage assumes boot.img and core.img at LBAs 0 and 1.
    # Move the two sector pointers to the BIOS partition, leaving both
    # the protective MBR's partition table and all GPT sectors intact.
    python3 - "$disk" "$work/core.img" "$bios" <<'PY'
import struct
import sys
from pathlib import Path

disk, core_file, lba = sys.argv[1:]
start = int(lba)
boot = bytearray(Path("/usr/lib/grub/i386-pc/boot.img").read_bytes())
core = bytearray(Path(core_file).read_bytes())
sectors = (len(core) + 511) // 512
# GRUB_BOOT_MACHINE_KERNEL_SECTOR and the last 12-byte blocklist
# entry in diskboot.img. Refuse an unfamiliar GRUB layout.
if (len(boot) != 512 or not 2 <= sectors <= 2048 or
        struct.unpack_from("<Q", boot, 0x5c)[0] != 1 or
        struct.unpack_from("<QHH", core, 500) != (2, sectors - 1, 0x820)):
    sys.exit("unsupported GRUB BIOS image layout or size")
struct.pack_into("<Q", boot, 0x5c, start)
struct.pack_into("<Q", core, 500, start + 1)
with open(disk, "r+b") as image:
    image.write(boot[:440])
    image.seek(start * 512)
    image.write(core)
PY
    grub-mkimage -O x86_64-efi -o "$work/BOOTX64.EFI" "${common[@]}" fat all_video
    grub-file --is-x86_64-efi "$work/BOOTX64.EFI"
    truncate -s 64M "$work/esp.fat"
    mkfs.fat -F 32 -n NOS-EFI "$work/esp.fat"
    mmd -i "$work/esp.fat" ::/EFI ::/EFI/BOOT
    mcopy -i "$work/esp.fat" "$work/BOOTX64.EFI" ::/EFI/BOOT/BOOTX64.EFI
    fsck.fat -n "$work/esp.fat"
    dd if="$work/esp.fat" of="$disk" bs=512 seek="$esp" conv=notrunc status=none
    sfdisk --verify "$disk"
fi
e2fsck -f -n "$disk?offset=$offset"
qemu-img convert -f raw -O qcow2 "$disk" "$work/disk.qcow2"
qemu-img check "$work/disk.qcow2"
mv "$work/disk.qcow2" "$output"
echo "Built $output ($arch, $size MiB, ext4 root labelled nos)"
