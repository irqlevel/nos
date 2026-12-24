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
        cp -r /usr/lib/grub/i386-pc "$tree/boot/grub/"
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
cp -n out/"$arch"/modules/*.ko "$tree/lib/modules/"
cp src/crates/base/crypto/cryptogams/LICENSE "$tree/lib/licenses/CRYPTOGAMS"
for nic in mlx4 mlx5; do
    cp "src/crates/drivers/net/$nic/LICENSE" "$tree/lib/licenses/$nic-LICENSE"
    cp "src/crates/drivers/net/$nic/NOTICE" "$tree/lib/licenses/$nic-NOTICE"
done
cp build/image/CLOUDHV.license "$tree/lib/licenses/CLOUDHV"

truncate -s "${size}M" "$disk"
parted -s "$disk" mklabel msdos
parted -s "$disk" mkpart primary ext4 1MiB 100%
parted -s "$disk" set 1 boot on
features=none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,64bit,flex_bg,sparse_super,large_file,huge_file,dir_nlink,extra_isize,metadata_csum
mkfs.ext4 -q -F -L nos -b 4096 -O "$features" -E offset=1048576,lazy_itable_init=0,lazy_journal_init=0 \
    -d "$tree" "$disk" "$((size - 1))M"
if [ "$arch" = x86_64 ]; then
    cat > "$work/early.cfg" <<'EOF'
serial --unit=0 --speed=115200
terminal_input serial console
terminal_output serial console
set root=(hd0,msdos1)
set prefix=(hd0,msdos1)/boot/grub
EOF
    grub-mkimage -O i386-pc -o "$work/core.img" -c "$work/early.cfg" \
        -p "(hd0,msdos1)/boot/grub" biosdisk part_msdos ext2 normal multiboot2 serial terminal
    test "$(stat -c %s "$work/core.img")" -le 1048064
    dd if=/usr/lib/grub/i386-pc/boot.img of="$disk" bs=440 count=1 conv=notrunc status=none
    dd if="$work/core.img" of="$disk" bs=512 seek=1 conv=notrunc status=none
fi
e2fsck -f -n "$disk?offset=1048576"
qemu-img convert -f raw -O qcow2 "$disk" "$work/disk.qcow2"
qemu-img check "$work/disk.qcow2"
mv "$work/disk.qcow2" "$output"
echo "Built $output ($arch, $size MiB, ext4 root labelled nos)"
