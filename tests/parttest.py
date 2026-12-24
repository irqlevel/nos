#!/usr/bin/env python3
"""Partition table test: boot with an MBR disk and a GPT disk attached, and
check what the kernel made of them.

The tables are written here, by hand, so the test needs no partitioning tool
and no privileges -- and so the bytes the kernel reads are exactly the bytes
this file says.

    tests/parttest.py                 # arm64 (HVF where there is one)
    tests/parttest.py --arch x86_64   # x86, over the ISO
    tests/parttest.py --tcg           # arm64 without HVF

arm64 checks the shell's view over the UDP shell as well as the kernel log;
x86 boots the ISO, whose command line carries no UDP shell, so it checks the
log alone. Exit code 0 = every check passed.
"""

import argparse
import os
import platform
import signal
import socket
import re
import struct
import subprocess
import sys
import tempfile
import time
import uuid
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)

SECTOR = 512
# The MBR disk's first partition carries an ext4 of PART_FS_MB, made on the
# host as a root is (scripts/mkrootfs.sh), so a filesystem can be mounted on
# it; both images are sparse, so their size costs nothing.
MBR_DISK_MB = 128
GPT_DISK_MB = 64
PART_FS_MB = 64
# Not "nos": root=auto takes the filesystem of that label, and none where two
# carry it
PART_FS_LABEL = "parttest"
SHELL_PORT = 9100

# The UDP shell's framing (scripts/udpsh.py)
SHELL_MAGIC = 0x4E4F5348
SHELL_HDR = struct.Struct("!IIHHHH")
SHELL_LAST = 1

# The MBR disk: a partition to put a filesystem on, and a smaller one kept
# raw, marked at its first sector
MBR_PARTS = ((2048, 147456, 0x83), (155648, 8192, 0x83))
# The GPT disk: first and last LBA, last included, and the slot of the table
# where it is not its place in this list. The third is in slot 11 --
# partition 12 -- past the eight slots the probe used to read, which left
# the rest of a disk cut into more unseen and said nothing.
GPT_PARTS = ((2048, 10239), (10240, 14335), (14336, 16383, 11))

# "Linux filesystem data" (0FC63DAF-8483-4772-8E79-3D69D8477DE4), stored the
# way a GPT stores it: the first three fields little-endian.
# Data1/Data2/Data3 are stored little-endian, the rest as printed.
LINUX_DATA_GUID = bytes.fromhex("af3dc60f" + "8384" + "7247" + "8e793d69d8477de4")
DISK_GUID = bytes(range(16))
# Each GPT partition's unique GUID, as its entry stores it: no two bytes the
# same, so that its text -- what `disks` gives as its id, `part:<GUID>` --
# shows whether the first three fields were turned round.
def gpt_unique(i):
    return bytes(range(0x10 * (i + 1), 0x10 * (i + 1) + 16))
# The MBR's disk signature: what its partitions' ids are made of, as Linux's
# PARTUUID -- `part:4e6f7331-01` for the first.
MBR_SIGNATURE = 0x4E6F7331

failures = []


def check(name, ok, detail=""):
    print(("PASS: " if ok else "FAIL: ") + name + ("\n      " + str(detail) if detail and not ok else ""),
          flush=True)
    if not ok:
        failures.append(name)
    return ok


def marker(index):
    """What the first sector of a partition is filled with, so a read of the
    partition can be told from a read of the disk around it."""
    return (("NOS PARTITION %d " % index).encode() * 32)[:SECTOR]


def sparse(path, size):
    with open(path, "wb") as f:
        f.truncate(size)


# QEMU's three PCI e1000 models. 82540EM has a second spelling.
E1000_MODELS = {
    "e1000": "82540EM",
    "e1000-82540em": "82540EM",
    "e1000-82544gc": "82544GC",
    "e1000-82545em": "82545EM",
}


def add_nic_arg(parser, x86_only=False):
    parser.add_argument("--nic", choices=["virtio", "igb", "e1000e", *E1000_MODELS], default="virtio",
                        help="QEMU network card (igb is the 82576, e1000e the 82574L, e1000 the 82540EM)" +
                             (" on x86_64 only" if x86_only else ""))


def module_path(arch, name):
    """Module `name` as the last build of `arch` made it -- the build whose
    images a test boots: in out/<arch>/modules, or out/<arch>-ubsan/modules
    after a UBSAN=1 build, which the Makefile's flavour stamp says. The other
    directory may hold the other flavour's, which loads just as well -- the
    ABI is the same -- and a gate on a UB build would then run a module
    without its checks, and pass."""
    try:
        with open(os.path.join(ROOT, "out", "flavor-" + arch)) as f:
            flavor = f.read().strip()
    except OSError:
        flavor = "plain"
    out = arch + ("-ubsan" if flavor.split("+")[0] == "ubsan" else "")
    return os.path.join(ROOT, "out", out, "modules", name + ".ko")


def put(path, lba, data):
    with open(path, "r+b") as f:
        f.seek(lba * SECTOR)
        f.write(data)


def mbr_image(path):
    """A disk with a plain MBR: two partitions, no GPT anywhere."""
    sparse(path, MBR_DISK_MB * 1024 * 1024)

    sector = bytearray(SECTOR)
    for i, (start, count, ptype) in enumerate(MBR_PARTS):
        at = 446 + i * 16
        sector[at] = 0x00                            # not bootable
        sector[at + 1:at + 4] = b"\xfe\xff\xff"      # CHS, which nothing reads
        sector[at + 4] = ptype
        sector[at + 5:at + 8] = b"\xfe\xff\xff"
        sector[at + 8:at + 12] = struct.pack("<I", start)
        sector[at + 12:at + 16] = struct.pack("<I", count)
    sector[440:444] = struct.pack("<I", MBR_SIGNATURE)
    sector[510:512] = b"\x55\xaa"
    put(path, 0, bytes(sector))

    for i, (start, _count, _type) in enumerate(MBR_PARTS):
        put(path, start, marker(i + 1))


def gpt_slot(i, part):
    """The table slot of the i-th of GPT_PARTS: its own where it names one."""
    return part[2] if len(part) > 2 else i


def gpt_image(path, size_mb=GPT_DISK_MB, parts=GPT_PARTS, unique=gpt_unique, disk_guid=DISK_GUID,
              marked=True, kind=LINUX_DATA_GUID):
    """A GPT disk: the protective MBR that says to look at LBA 1, a header
    with the checksum the kernel verifies, and an entry array -- this test's
    partitions, or `parts` (first and last LBA each, and a slot of the table
    where it is not the i-th) of `size_mb`, the i-th's unique GUID
    `unique(i)`, as nbs-test.py makes its hosts' pools."""
    total = size_mb * 1024 * 1024 // SECTOR
    sparse(path, size_mb * 1024 * 1024)

    # The protective MBR: one entry of type 0xEE over the whole disk
    sector = bytearray(SECTOR)
    at = 446
    sector[at + 1:at + 4] = b"\x00\x02\x00"
    sector[at + 4] = 0xEE
    sector[at + 5:at + 8] = b"\xff\xff\xff"
    sector[at + 8:at + 12] = struct.pack("<I", 1)
    sector[at + 12:at + 16] = struct.pack("<I", min(total - 1, 0xFFFFFFFF))
    sector[510:512] = b"\x55\xaa"
    put(path, 0, bytes(sector))

    entries = bytearray(128 * 128)
    for i, part in enumerate(parts):
        first, last = part[0], part[1]
        at = gpt_slot(i, part) * 128
        entries[at:at + 16] = kind
        entries[at + 16:at + 32] = unique(i)
        entries[at + 32:at + 40] = struct.pack("<Q", first)
        entries[at + 40:at + 48] = struct.pack("<Q", last)
    put(path, 2, bytes(entries))

    header = bytearray(92)
    header[0:8] = b"EFI PART"
    header[8:12] = struct.pack("<I", 0x00010000)     # revision 1.0
    header[12:16] = struct.pack("<I", 92)
    header[16:20] = b"\x00\x00\x00\x00"              # the checksum, taken last
    header[24:32] = struct.pack("<Q", 1)             # this header
    header[32:40] = struct.pack("<Q", total - 1)     # the backup, not written
    header[40:48] = struct.pack("<Q", 34)
    header[48:56] = struct.pack("<Q", total - 34)
    header[56:72] = disk_guid
    header[72:80] = struct.pack("<Q", 2)             # the entry array
    header[80:84] = struct.pack("<I", 128)           # slots
    header[84:88] = struct.pack("<I", 128)           # bytes each
    header[88:92] = struct.pack("<I", zlib.crc32(bytes(entries)) & 0xFFFFFFFF)
    header[16:20] = struct.pack("<I", zlib.crc32(bytes(header)) & 0xFFFFFFFF)
    put(path, 1, bytes(header))

    if marked:
        for i, part in enumerate(parts):
            put(path, part[0], marker(i + 1))


class Shell:
    """The UDP shell, answering whole (the framing of scripts/udpsh.py)."""

    def __init__(self, timeout=60):
        self.seq = 0
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.settimeout(timeout)

    def run(self, cmd):
        self.seq += 1
        body = cmd.encode()
        self.sock.sendto(SHELL_HDR.pack(SHELL_MAGIC, self.seq, 0, 0, len(body), 0) + body,
                         ("127.0.0.1", SHELL_PORT))
        chunks, last = {}, None
        while True:
            data, _ = self.sock.recvfrom(4096)
            magic, seq, idx, flags, length, _ = SHELL_HDR.unpack(data[:SHELL_HDR.size])
            if magic != SHELL_MAGIC or seq != self.seq:
                continue
            chunks[idx] = data[SHELL_HDR.size:SHELL_HDR.size + length]
            if flags & SHELL_LAST:
                last = idx
            if last is not None and len(chunks) == last + 1:
                out = b"".join(chunks[i] for i in range(last + 1)).decode(errors="replace")
                print("  $ " + cmd + "".join("\n    " + line for line in out.splitlines()), flush=True)
                return out


def wait_log(log, marker_text, timeout):
    start = time.time()
    while time.time() - start < timeout:
        text = open(log, errors="replace").read() if os.path.exists(log) else ""
        if marker_text in text:
            return True
        if "PANIC" in text:
            print(text[-3000:])
            sys.exit("kernel panic")
        time.sleep(0.5)
    return False


def kill(p):
    if p is not None and p.poll() is None:
        p.send_signal(signal.SIGTERM)
        try:
            p.wait(10)
        except subprocess.TimeoutExpired:
            p.kill()


def dump_bytes(out):
    """The byte columns of a `diskread` hex dump, without the addresses --
    what makes two reads of the same data comparable."""
    rows = []
    for line in out.splitlines():
        if ":" in line:
            rows.append(line.split(":", 1)[1].split())
    return rows


def mkrootfs(image, fstype="ext4", label="nos", size_mb=64):
    """A root image of 64 MiB and 1 KiB blocks: ext4, as new installs get,
    or ext2, as the roots made before it are."""
    subprocess.run([os.path.join(ROOT, "scripts", "mkrootfs.sh"), image, str(size_mb), "", "1024"],
                   cwd=ROOT, check=True, stdout=subprocess.DEVNULL,
                   env=dict(os.environ, FSTYPE=fstype, LABEL=label))


def copy_in(src, dst, lba):
    """src's bytes into dst from sector lba on, its runs of zeros left as the
    holes they are"""
    chunk = 1 << 20
    with open(src, "rb") as s, open(dst, "r+b") as d:
        at = lba * SECTOR
        while True:
            data = s.read(chunk)
            if not data:
                break
            if data.count(0) != len(data):
                d.seek(at)
                d.write(data)
            at += len(data)


def disks_of(tmp):
    root = os.path.join(tmp, "root.img")
    mbr = os.path.join(tmp, "mbr.img")
    gpt = os.path.join(tmp, "gpt.img")
    part_fs = os.path.join(tmp, "part1.img")
    mkrootfs(root)
    mbr_image(mbr)
    mkrootfs(part_fs, label=PART_FS_LABEL, size_mb=PART_FS_MB)
    start, count, _type = MBR_PARTS[0]
    assert PART_FS_MB * 1024 * 1024 <= count * SECTOR, "the ext4 is bigger than its partition"
    copy_in(part_fs, mbr, start)
    gpt_image(gpt)
    return root, mbr, gpt


PART_LINE = re.compile(r"part: (\w+) start (\d+) size (\d+)")


def expected_parts():
    """Every (start, sectors) the two tables written above ask for. The four
    are distinct, so a partition can be recognised by its pair alone -- which
    is what keeps this test from caring which disk QEMU hands the kernel
    first (arm64 gives the virtio-mmio slots out in reverse)."""
    mbr = [(start, count) for start, count, _type in MBR_PARTS]
    gpt = [(part[0], part[1] - part[0] + 1) for part in GPT_PARTS]
    return mbr, gpt


def expected_numbers():
    """The number each table's partitions are named by: an MBR's its entry's,
    a GPT's its slot's, one up."""
    return ([i + 1 for i in range(len(MBR_PARTS))],
            [gpt_slot(i, part) + 1 for i, part in enumerate(GPT_PARTS)])


def log_checks(log):
    """What the probe traced, on either architecture."""
    text = open(log, errors="replace").read()
    traced = " | ".join(l.split(": ", 1)[-1] for l in text.splitlines() if "part:" in l)

    parts = {}
    for line in text.splitlines():
        found = PART_LINE.search(line)
        if found:
            parts[found.group(1)] = (int(found.group(2)), int(found.group(3)))

    mbr, gpt = expected_parts()
    check("log: the %d partitions written, and only those" % (len(mbr) + len(gpt)),
          sorted(parts.values()) == sorted(mbr + gpt), traced)

    for name, pairs, numbers in zip(("mbr", "gpt"), (mbr, gpt), expected_numbers()):
        on = [n for n, p in parts.items() if p in pairs]
        disk = os.path.commonprefix(on) if on else ""
        got = sorted(int(n[len(disk):]) for n in on if n[len(disk):].isdigit())
        check("log: the %s partitions are on one disk, numbered %s" % (name, ", ".join(map(str, numbers))),
              len(on) == len(pairs) and got == sorted(numbers), traced)

    check("log: nothing on the table-less root disk", len(parts) == len(mbr) + len(gpt), traced)
    check("log: three disks looked at", "on 3 disks" in text, traced)
    return parts


def shell_checks(sh, parts):
    mbr, gpt = expected_parts()
    listing = sh.run("disks")

    rows = {}
    for line in listing.splitlines():
        fields = line.split()
        if len(fields) >= 2 and fields[1].isdigit():
            rows[fields[0]] = int(fields[1])

    for name, (_start, count) in parts.items():
        check("disks lists %s with %d sectors" % (name, count),
              rows.get(name) == count, listing)

    """Which disk carries which table, asked of the kernel rather than
    assumed: the disks are the names in `disks` that are not partitions."""
    disks = [n for n in rows if n not in parts]
    tables = {}
    for disk in sorted(disks):
        out = sh.run("partitions " + disk)
        tables[disk] = out
        kind = out.split()[0].rstrip(",") if out.split() else ""
        check("partitions %s answers" % disk, kind in ("mbr", "gpt", "no"), out)

    mbr_disk = [d for d, out in tables.items() if out.lstrip().startswith("mbr")]
    gpt_disk = [d for d, out in tables.items() if out.lstrip().startswith("gpt")]
    bare = [d for d, out in tables.items() if out.lstrip().startswith("no partition table")]
    check("one disk reads as mbr", len(mbr_disk) == 1, tables)
    check("one disk reads as gpt", len(gpt_disk) == 1, tables)
    check("the root disk reads as untabled", len(bare) == 1, tables)
    if not (mbr_disk and gpt_disk):
        return

    # Each partition's id in `disks`: a GPT one's unique GUID as its text,
    # an MBR one's the disk's signature and its number.
    lines = {l.split()[0]: l for l in listing.splitlines() if l.split()}
    for i, part in enumerate(GPT_PARTS):
        name = gpt_disk[0] + str(gpt_slot(i, part) + 1)
        want = "part:" + str(uuid.UUID(bytes_le=gpt_unique(i)))
        check("disks gives %s its GUID as its id, %s" % (name, want), want in lines.get(name, ""), listing)
    for i in range(len(MBR_PARTS)):
        name = mbr_disk[0] + str(i + 1)
        want = "part:%08x-%02x" % (MBR_SIGNATURE, i + 1)
        check("disks gives %s the MBR's signature and its number as its id, %s" % (name, want),
              want in lines.get(name, ""), listing)

    out = tables[mbr_disk[0]]
    check("the mbr table has both entries and their type",
          all(str(start) in out for start, _c in mbr) and "0x83" in out, out)

    out = tables[gpt_disk[0]]
    check("the gpt header checksum was accepted", "MISMATCH" not in out, out)
    check("the gpt table names the type guid",
          "0FC63DAF-8483-4772-8E79-3D69D8477DE4" in out, out)
    check("the gpt table has every entry, the one in slot 11 among them",
          all(str(start) in out for start, _c in gpt), out)

    # The offset: a partition's sector 0 is its first sector on the disk
    disk = mbr_disk[0]
    raw = disk + "2"
    start, count = parts[raw]
    inside = dump_bytes(sh.run("diskread %s 0" % raw))
    behind = dump_bytes(sh.run("diskread %s %d" % (disk, start)))
    check("%s sector 0 is %s sector %d" % (raw, disk, start),
          bool(inside) and inside == behind)
    check("%s sector 0 carries the marker" % raw,
          bool(inside) and bytes(int(b, 16) for b in inside[0]).startswith(b"NOS PARTITION 2"))

    # And the end: a read past the partition is refused, not served from the
    # disk behind it
    past = sh.run("diskread %s %d" % (raw, count))
    check("a read past %s is refused" % raw, "read error" in past, past)

    # The claim: what the probe registers is linked to the disk it is on, so
    # a filesystem mounted on the partition keeps writers off both.
    fs = disk + "1"
    sh.run("mkdir /mnt")
    mounted = sh.run("mount ext4 %s /mnt" % fs)
    check("mounting the ext4 on %s" % fs, "mounted ext4 on /mnt (rw)" in mounted, mounted)

    # The filesystem occupies only 64 MiB inside a 72 MiB partition.
    # lsblk reports block geometry, including the partition's real start.
    tree = sh.run("lsblk -b")
    check("lsblk ID is the last column", tree.splitlines()[0].split()[-2:] == ["MOUNTPOINT", "ID"], tree)
    parent = None
    seen = {}
    ids = {}
    for line in tree.splitlines():
        fields = line.split(None, 6)
        if len(fields) != 7:
            continue
        name, kind, size, offset, state, fstype, path_and_id = fields
        if kind in ("disk", "part"):
            ids[name.lstrip("|`-")] = path_and_id.split()[-1]
        if kind == "disk":
            parent = name
            seen[name] = (size, offset)
        elif kind == "part":
            check("lsblk parent of " + name, name.startswith(("|-", "`-")) and parent is not None
                  and name[2:].startswith(parent), line)
            seen[name[2:]] = (size, offset)
    wanted = {name: (str(count * SECTOR), str(parts[name][0] * SECTOR) if name in parts else "-")
              for name, count in rows.items()}
    check("lsblk shows all block sizes and relative offsets in bytes", seen == wanted, tree)
    expected_ids = {name: lines[name].partition("bytes/sector")[2].strip() or "-" for name in rows}
    check("lsblk IDs match disks for whole disks, MBR and GPT partitions", ids == expected_ids, tree)
    check("lsblk associates the mounted partition with /mnt", any(fs in line and "ext4" in line and
          "/mnt (rw)" in line for line in tree.splitlines()), tree)
    check("lsblk shows no ID for procfs", re.search(r"virtual.*procfs\s+/proc \(ro\)\s+-$", tree, re.M), tree)
    mib = sh.run("lsblk -m")
    check("lsblk geometry in MiB", re.search(r"\b%s\s+part\s+72\s+1\s" % fs, mib), mib)
    check("lsblk rejects unknown arguments", "usage: lsblk" in sh.run("lsblk --unknown"))

    refused = sh.run("diskwrite %s %d 55" % (disk, parts[fs][0]))
    check("a write to the disk under a mounted partition is refused",
          "in use by" in refused, refused)
    refused = sh.run("diskwrite %s 0 55" % fs)
    check("a write to the mounted partition itself is refused",
          "in use by" in refused, refused)

    sh.run("umount /mnt")
    tree = sh.run("lsblk")
    check("lsblk human units and unmount", "/mnt" not in tree and
          re.search(r"\b%s\s+part\s+72\.0M\s+1\.0M\s" % fs, tree), tree)
    allowed = sh.run("diskwrite %s %d 55" % (disk, parts[fs][0]))
    check("and it is allowed again once unmounted", "in use by" not in allowed, allowed)


def arm64(tmp, tcg):
    root, mbr, gpt = disks_of(tmp)
    log = os.path.join(tmp, "serial.log")

    hvf = platform.system() == "Darwin" and platform.machine() == "arm64" and not tcg
    accel = ["-accel", "hvf", "-cpu", "host"] if hvf else ["-accel", "tcg", "-cpu", "cortex-a72"]

    argv = ["qemu-system-aarch64", "-M", "virt,gic-version=3", "-smp", "4", "-m", "1024"] + accel + [
        "-kernel", os.path.join(ROOT, "nos-arm64.img"),
        "-append", "root=auto udpshell=%d" % SHELL_PORT,
        "-global", "virtio-mmio.force-legacy=false",
        "-drive", "file=%s,format=raw,id=hd0,if=none" % root, "-device", "virtio-blk-device,drive=hd0",
        "-drive", "file=%s,format=raw,id=hd1,if=none" % mbr, "-device", "virtio-blk-device,drive=hd1",
        "-drive", "file=%s,format=raw,id=hd2,if=none" % gpt, "-device", "virtio-blk-device,drive=hd2",
        "-device", "virtio-net-device,netdev=net0",
        "-netdev", "user,id=net0,hostfwd=udp::%d-:%d" % (SHELL_PORT, SHELL_PORT),
        "-serial", "file:" + log, "-display", "none"]

    p = subprocess.Popen(argv, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        if not check("boots", wait_log(log, "boot: complete", 120 if hvf else 300)):
            return
        parts = log_checks(log)
        shell_checks(Shell(), parts)
    finally:
        kill(p)


def x86(tmp):
    root, mbr, gpt = disks_of(tmp)
    log = os.path.join(tmp, "serial.log")

    argv = ["qemu-system-x86_64", "-display", "none", "-m", "1G", "-smp", "2",
            "-cdrom", os.path.join(ROOT, "nos.iso"),
            "-drive", "file=%s,format=raw,id=hd0,if=none" % root,
            "-device", "virtio-blk-pci,drive=hd0,disable-legacy=on,disable-modern=off",
            "-drive", "file=%s,format=raw,id=hd1,if=none" % mbr,
            "-device", "virtio-blk-pci,drive=hd1,disable-legacy=on,disable-modern=off",
            "-drive", "file=%s,format=raw,id=hd2,if=none" % gpt,
            "-device", "virtio-blk-pci,drive=hd2,disable-legacy=on,disable-modern=off",
            "-serial", "file:" + log]

    p = subprocess.Popen(argv, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        if not check("boots", wait_log(log, "boot: complete", 300)):
            return
        log_checks(log)
    finally:
        kill(p)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--arch", choices=("aarch64", "x86_64"), default="aarch64")
    ap.add_argument("--tcg", action="store_true", help="arm64: do not use HVF")
    args = ap.parse_args()

    with tempfile.TemporaryDirectory(prefix="nos-parttest-") as tmp:
        if args.arch == "aarch64":
            arm64(tmp, args.tcg)
        else:
            x86(tmp)

    print()
    if failures:
        print("FAILED: " + ", ".join(failures))
        return 1
    print("parttest: OK (%s)" % args.arch)
    return 0


if __name__ == "__main__":
    sys.exit(main())
