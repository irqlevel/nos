#!/usr/bin/env python3
"""Create a NOS1 mirror from a fresh sparse image, or export a clean member."""
import argparse
import contextlib
import errno
import os
import stat
import struct
import zlib

SECTOR = 512
SUPER = 8 * SECTOR
MAP = 16 * SECTOR
REGION = 65536
PER_PAGE = (SECTOR - 32) * 4
CLEAN = (1 << 64) - 1


def require(condition, why):
    if not condition:
        raise ValueError(why)


def read(fd, pos, size):
    data = os.pread(fd, size, pos)
    require(len(data) == size, "short mirror read")
    return data


def write(fd, pos, data):
    require(os.pwrite(fd, data, pos) == len(data), "short mirror write")


def checksum(header):
    data = header[:216] + bytes(4) + header[220:260]
    total = sum(struct.unpack("<65I", data))
    return (total + (total >> 32)) & 0xffffffff


def header(uuid, role, offset, size):
    # Shared event/role layout with mdraid::Member, distinct magic.
    data = bytearray(4096)
    struct.pack_into("<4sI8x16s", data, 0, b"NOS1", 1, uuid)
    struct.pack_into("<I4xQ4xI", data, 72, 1, size // SECTOR, 2)
    struct.pack_into("<QQQ8xI4x16s", data, 128, offset // SECTOR, size // SECTOR, 8, role, os.urandom(16))
    struct.pack_into("<QQ4xI", data, 200, 1, CLEAN, 2)
    data[258] = 1
    struct.pack_into("<I", data, 216, checksum(data))
    return data


def pages(size):
    return (size // REGION + PER_PAGE - 1) // PER_PAGE


def location(region):
    page, slot = divmod(region, PER_PAGE)
    return page * SECTOR + 32 + slot // 4, 2 * (slot % 4)


def extents(fd, size):
    # A tmpfs page containing even one nonzero byte is data. Expand
    # outwards to whole regions, taking the padding from the zero holes.
    pos = 0
    while pos < size:
        try:
            start = os.lseek(fd, pos, os.SEEK_DATA)
        except OSError as error:
            if error.errno == errno.ENXIO:
                return
            raise
        end = os.lseek(fd, start, os.SEEK_HOLE)
        require(pos <= start < end <= size, "invalid sparse extent")
        pos = (end + REGION - 1) // REGION * REGION
        yield start // REGION * REGION, pos


def create(members, uuid, size, offset, image):
    require(size > 0 and size % REGION == 0 and offset % REGION == 0
            and offset >= MAP + pages(size) * SECTOR, "invalid mirror geometry")
    require(len(uuid) == 16 and any(uuid), "invalid mirror UUID")
    require(len(members) == 2 and not os.path.sameopenfile(*members), "need distinct members")
    for fd in members:
        require(os.lseek(fd, 0, os.SEEK_END) == offset + size, "unexpected member size")
    # Invalidate previous signatures before overwriting any old data.
    for fd in members:
        write(fd, SUPER, bytes(4096))
        os.fsync(fd)
    bitmap = bytearray(pages(size) * SECTOR)
    copied = 0
    if image is not None:
        info = os.fstat(image)
        require(stat.S_ISREG(info.st_mode) and info.st_size == size, "wrong staging image")
        for start, end in extents(image, size):
            for pos in range(start, end, 16 * REGION):
                data = read(image, pos, min(end - pos, 16 * REGION))
                for fd in members:
                    write(fd, offset + pos, data)
                copied += len(data)
            for region in range(start // REGION, end // REGION):
                byte, shift = location(region)
                bitmap[byte] |= 1 << shift
    for i in range(pages(size)):
        pos = i * SECTOR
        struct.pack_into("<4s16sQ", bitmap, pos + 4, b"MAP1", uuid, i)
        struct.pack_into("<I", bitmap, pos, zlib.crc32(bitmap[pos + 4:pos + SECTOR]))
    for fd in members:
        write(fd, MAP, bitmap)
        os.fsync(fd)
    # A valid header always names a durable image, even on a lone member.
    for role, fd in enumerate(members):
        write(fd, SUPER, header(uuid, role, offset, size))
        os.fsync(fd)
    print(f"NOS1: {copied // REGION} of {size // REGION} regions initialized per disk, "
          f"{len(bitmap)} bitmap bytes")


def export(fd, path):
    data = read(fd, SUPER, 4096)
    uuid = data[16:32]
    offset, size, superblock, recovery, role = struct.unpack_from("<QQQQI", data, 128)
    slots, = struct.unpack_from("<I", data, 220)
    roles = struct.unpack_from("<HH", data, 256)
    require(data[:12] == b"NOS1\x01" + bytes(7) and any(uuid) and slots == 2
            and struct.unpack_from("<I", data, 216)[0] == checksum(data)
            and struct.unpack_from("<IIQII", data, 72) == (1, 0, size, 0, 2)
            and superblock == 8 and recovery == 0 and role in (0, 1) and roles[role] == role
            and struct.unpack_from("<Q", data, 208)[0] == CLEAN, "need a clean active NOS1 member")
    offset *= SECTOR
    size *= SECTOR
    require(size > 0 and size % REGION == 0 and MAP + pages(size) * SECTOR <= offset
            and offset + size <= os.lseek(fd, 0, os.SEEK_END), "invalid member geometry")
    bitmap = read(fd, MAP, pages(size) * SECTOR)
    for i in range(pages(size)):
        page = bitmap[i * SECTOR:(i + 1) * SECTOR]
        require(page[:32] == struct.pack("<I4s16sQ", zlib.crc32(page[4:]), b"MAP1", uuid, i)
                and not any(b & 0xaa for b in page[32:]), "dirty or damaged mirror map")
    with open(path, "xb", opener=lambda name, flags: os.open(name, flags, 0o600)) as out:
        out.truncate(size)
        for region in range(size // REGION):
            byte, shift = location(region)
            if bitmap[byte] & (1 << shift):
                pos = region * REGION
                write(out.fileno(), pos, read(fd, offset + pos, REGION))
        os.fsync(out.fileno())
    print(f"exported {uuid.hex()} role {role}, events {struct.unpack_from('<Q', data, 200)[0]}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="action", required=True)
    backup = modes.add_parser("export")
    backup.add_argument("member")
    backup.add_argument("destination")
    new = modes.add_parser("create", help="internal use by nos-install, overwrites two partitions")
    new.add_argument("uuid")
    new.add_argument("size", type=int)
    new.add_argument("offset", type=int)
    new.add_argument("members", nargs=2)
    new.add_argument("--image")
    args = parser.parse_args()
    with contextlib.ExitStack() as stack:
        def opened(path, flags):
            fd = os.open(path, flags | os.O_EXCL)
            stack.callback(os.close, fd)
            return fd
        if args.action == "export":
            export(opened(args.member, os.O_RDONLY), args.destination)
        else:
            members = [opened(path, os.O_RDWR) for path in args.members]
            parents = set()
            for fd in members:
                info = os.fstat(fd)
                require(stat.S_ISBLK(info.st_mode), "expected block devices")
                dev = info.st_rdev
                node = os.path.realpath(f"/sys/dev/block/{os.major(dev)}:{os.minor(dev)}")
                require(os.path.isfile(os.path.join(node, "partition")), "expected a partition")
                parents.add(os.path.dirname(node))
            require(len(parents) == 2, "expected separate disks")
            image = opened(args.image, os.O_RDONLY) if args.image else None
            create(members, bytes.fromhex(args.uuid), args.size, args.offset, image)


if __name__ == "__main__":
    main()
