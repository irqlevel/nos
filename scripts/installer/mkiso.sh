#!/bin/sh
# The installer ISO, made inside the Alpine container scripts/installer/build.sh
# runs: /installer is scripts/installer, read-only; /work holds in/ (the
# system image, the answers), apk-cache/ and, at the end, the ISO.
#
# The installer is one Linux kernel and its initramfs -- the whole system,
# run from memory, so that the medium is read by the firmware and GRUB
# alone and a slow virtual CD is let go of as soon as it has booted -- and
# the system image in a second initramfs, as it was built. The ISO's GRUB
# boots it, by BIOS or UEFI, or the image's own kernel.
set -eu

BRANCH=v3.24
MIRROR=https://dl-cdn.alpinelinux.org/alpine
CACHE=/work/apk-cache
ROOTFS=/tmp/rootfs
TREE=/tmp/iso

printf '%s/%s/main\n%s/%s/community\n' "$MIRROR" "$BRANCH" "$MIRROR" "$BRANCH" > /etc/apk/repositories
apk add -q --cache-dir "$CACHE" grub grub-bios grub-efi xorriso mtools squashfs-tools cpio iucode-tool

# Alpine 3.24 ships mdadm 4.3. Its --write-zeroes can wait forever
# when two children finish together (upstream 1a5c0e60 and 539ad6e6).
# Build against the installer's musl. Only the source archive is cached,
# and the SHA-512 from Alpine's mdadm 4.6 APKBUILD also covers cache hits.
MDADM=mdadm-4.6
ARCHIVE=$MDADM.tar.gz
SHA512=d11eefdffedefecea0786f7ec034305339b7d93d75916eb9501726de0a296dc668c8d0091d1c130805a5d47122ad6d944e46bd723430c15414a360c35d8b06be
apk add -q --cache-dir "$CACHE" build-base linux-headers pkgconf coreutils curl
if [ ! -f "/work/$ARCHIVE" ]; then
    curl -fsSL --retry 3 --connect-timeout 15 --max-time 120 \
        "https://distfiles.alpinelinux.org/distfiles/edge/$ARCHIVE" -o "/tmp/$ARCHIVE"
    echo "$SHA512  /tmp/$ARCHIVE" | sha512sum -c -
    cp "/tmp/$ARCHIVE" "/work/$ARCHIVE"
fi
echo "$SHA512  /work/$ARCHIVE" | sha512sum -c -
mkdir /tmp/mdadm
tar -xzf "/work/$ARCHIVE" -C /tmp/mdadm --strip-components=1
make -s -j4 -C /tmp/mdadm CXFLAGS="-O2 -DNO_LIBUDEV -Wno-error" \
    DESTDIR=/tmp/md-tools STRIP=-s install-bin install-udev

# ---- the installer's system --------------------------------------------

rm -rf "$ROOTFS"
mkdir -p "$ROOTFS/etc/apk" "$ROOTFS/proc" "$ROOTFS/dev" "$ROOTFS/sys"
cp -a /etc/apk/keys "$ROOTFS/etc/apk/"
cp /etc/apk/repositories "$ROOTFS/etc/apk/"
# The packages' install scripts run in a chroot: busybox's makes its links
# through /proc, the kernel's runs depmod and mkinitfs. GRUB's are left out:
# its trigger makes a grub.cfg for the system it is installed in, and finds
# no disk under a chroot's / -- the installer runs grub-install for the
# disk it makes nos's, and needs GRUB's tools and modules alone
mount -t proc proc "$ROOTFS/proc"
mount --bind /dev "$ROOTFS/dev"
mount --bind /sys "$ROOTFS/sys"
trap 'umount "$ROOTFS/sys" "$ROOTFS/dev" "$ROOTFS/proc" 2>/dev/null || true' EXIT
# shellcheck disable=SC2046
apk add -q --root "$ROOTFS" --initdb --cache-dir "$CACHE" $(grep -v -e '^#' -e '^grub' /installer/packages)
# shellcheck disable=SC2046
apk add -q --root "$ROOTFS" --no-scripts --cache-dir "$CACHE" $(grep '^grub' /installer/packages)
umount "$ROOTFS/sys" "$ROOTFS/dev" "$ROOTFS/proc"
trap - EXIT

KVER=$(ls "$ROOTFS/lib/modules")
[ "$(echo "$KVER" | wc -l)" = 1 ] || { echo "mkiso.sh: kernels: $KVER" >&2; exit 1; }
cp "$ROOTFS/boot/vmlinuz-lts" /tmp/vmlinuz
# Intel's microcode as nos-install takes it, a file a CPU signature in
# /lib/firmware/intel-ucode (as Debian's package has it): Alpine's is one
# early initramfs of all of them, in /boot
rm -rf /tmp/ucode
mkdir -p /tmp/ucode "$ROOTFS/lib/firmware/intel-ucode"
(cd /tmp/ucode && cpio -idm --quiet < "$ROOTFS/boot/intel-ucode.img")
iucode_tool -q --write-firmware="$ROOTFS/lib/firmware/intel-ucode" /tmp/ucode/kernel/x86/microcode/GenuineIntel.bin
[ -n "$(ls "$ROOTFS/lib/firmware/intel-ucode")" ] || { echo "mkiso.sh: no microcode split out" >&2; exit 1; }
# What the installer has no use for: the kernel and the initramfs Alpine
# makes for itself (the ISO carries them apart), documentation, and the
# drivers of hardware no server's installer meets -- graphics cards' own
# (the console is the firmware's framebuffer, simpledrm), sound, radios,
# cameras -- which are a third of the modules
rm -rf "$ROOTFS/boot"/* "$ROOTFS/usr/share/man" "$ROOTFS/usr/share/doc" "$ROOTFS/usr/share/info"
M=$ROOTFS/lib/modules/$KVER/kernel
rm -rf "$M/drivers/gpu/drm/amd" "$M/drivers/gpu/drm/nouveau" "$M/drivers/gpu/drm/i915" \
    "$M/drivers/gpu/drm/xe" "$M/drivers/gpu/drm/radeon" "$M/sound" "$M/drivers/media" \
    "$M/drivers/net/wireless" "$M/net/wireless" "$M/net/mac80211" "$M/net/bluetooth" \
    "$M/drivers/bluetooth" "$M/drivers/staging" "$M/drivers/iio" "$M/drivers/infiniband"
# The rootfs's own kmod, which reads its kernel's compressed modules; the
# link to the kernel the package keeps beside them points at what /boot no
# longer holds
if [ -L "$ROOTFS/lib/modules/$KVER/vmlinuz" ]; then
    rm -f "$ROOTFS/lib/modules/$KVER/vmlinuz"
fi
chroot "$ROOTFS" depmod "$KVER"

cp -a /tmp/md-tools/. "$ROOTFS/"
version=$(chroot "$ROOTFS" /sbin/mdadm --version 2>&1)
echo "mkiso.sh: $version"
case "$version" in
    "mdadm - v${MDADM#mdadm-} - "*) ;;
    *) echo "mkiso.sh: unexpected mdadm version" >&2; exit 1 ;;
esac

# Only an explicit install may start MD. Auto-assembly by udev can start
# recovery on disks the installer was never asked to touch.
mkdir -p "$ROOTFS/etc/udev/rules.d"
ln -sf /dev/null "$ROOTFS/etc/udev/rules.d/64-md-raid-assembly.rules"

# The installer's own files
install -m 0755 /installer/init "$ROOTFS/init"
install -d "$ROOTFS/usr/lib/nos-installer" "$ROOTFS/etc/nos-installer"
install -m 0755 /installer/sysinit /installer/run-setup "$ROOTFS/usr/lib/nos-installer/"
install -m 0755 /installer/nos-setup "$ROOTFS/usr/sbin/nos-setup"
echo nos-installer > "$ROOTFS/etc/hostname"
apk info -q -v --root "$ROOTFS" > /tmp/packages.txt
echo "$MDADM" >> /tmp/packages.txt
sort -o /tmp/packages.txt /tmp/packages.txt
cp /tmp/packages.txt "$ROOTFS/etc/nos-installer/packages"
if [ -f /work/in/answers ]; then
    install -m 0600 /work/in/answers "$ROOTFS/etc/nos-installer/answers"
fi

mkdir -p "$TREE/boot/grub"
(cd "$ROOTFS" && find . | sort | cpio -o -H newc --quiet) | gzip -9 > "$TREE/boot/initramfs"

# ---- the system image, and its kernel ----------------------------------

# Keep the release image directly accessible to ISO readers. GRUB wraps
# these two files in a newc archive in memory when it boots the installer.
rm -rf /tmp/kernel
cp /work/in/nos-x86_64.squashfs "$TREE/"
(cd "$TREE" && sha256sum nos-x86_64.squashfs > SHA256SUMS)
cp /tmp/packages.txt "$TREE/nos-installer-packages.txt"
mkdir "$TREE/sources"
cp "/work/$ARCHIVE" /installer/mkiso.sh "$TREE/sources/"
unsquashfs -no-progress -d /tmp/kernel /work/in/nos-x86_64.squashfs boot/kernel64.elf VERSION lib/licenses/CRYPTOGAMS >/dev/null
cp /tmp/kernel/lib/licenses/CRYPTOGAMS "$TREE/LICENSE-CRYPTOGAMS"
cp /tmp/kernel/boot/kernel64.elf "$TREE/boot/kernel64.elf"

cp /tmp/vmlinuz "$TREE/boot/vmlinuz"
cp /installer/grub.cfg "$TREE/boot/grub/grub.cfg"
{
    echo "nos installer"
    sed 's/^/image /' /tmp/kernel/VERSION
    echo "alpine $(cat "$ROOTFS/etc/alpine-release") kernel $KVER"
} > "$TREE/VERSION"

rm -f /work/nos-installer-x86_64.iso
grub-mkrescue -o /work/nos-installer-x86_64.iso "$TREE" -- -volid NOS_INSTALLER >/dev/null 2>&1 ||
    { grub-mkrescue -o /work/nos-installer-x86_64.iso "$TREE" -- -volid NOS_INSTALLER; exit 1; }
cp /tmp/packages.txt /work/packages.txt
echo "mkiso.sh: kernel $KVER, initramfs $(($(wc -c < "$TREE/boot/initramfs") / 1048576)) MiB," \
    "image $(($(wc -c < "$TREE/nos-x86_64.squashfs") / 1048576)) MiB, $(wc -l < /tmp/packages.txt) packages"
