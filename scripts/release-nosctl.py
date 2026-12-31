#!/usr/bin/env python3
"""Verify the independently staged payloads before publishing a tag."""
import hashlib
from pathlib import Path
import re
import shutil
import struct
import sys

IMAGES = ("nos-installer-x86_64.iso", "nos-x86_64.squashfs", "nos-x86_64.qcow2", "nos-arm64.qcow2")
LINUX = ("nosctl-linux-x86_64", "nosctl-linux-arm64")
MAC = ("nosctl-macos-universal",)
ALL = IMAGES + LINUX + MAC


def require(condition, reason):
    if not condition:
        raise SystemExit(reason)


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def binary(path):
    # Check the architecture again after artifact transfer, independent
    # of the name that the build job put on the executable.
    with path.open("rb") as f:
        header = f.read(48)
        if path.name in LINUX:
            machine = {LINUX[0]: 62, LINUX[1]: 183}[path.name]
            require(header.startswith(b"\x7fELF\x02\x01") and int.from_bytes(header[18:20], "little") == machine,
                    f"wrong ELF architecture in {path}")
            return
        require(header[:8] == struct.pack(">II", 0xcafebabe, 2), f"expected Universal 2 in {path}")
        cpus = set()
        for arch in (8, 28):
            cpu, _, start, size, _ = struct.unpack_from(">5I", header, arch)
            f.seek(start)
            require(size >= 32 and start + size <= path.stat().st_size and
                    f.read(8) == struct.pack("<II", 0xfeedfacf, cpu), f"invalid Mach-O slice in {path}")
            cpus.add(cpu)
        require(cpus == {0x1000007, 0x100000c}, f"wrong macOS slices in {path}")


def verify(directory, names):
    files = list(directory.iterdir())
    require(all(p.is_file() and not p.is_symlink() for p in files) and
            {p.name for p in files} == set(names) | {"SHA256SUMS"}, f"unexpected files in {directory}")
    sums = {}
    for line in (directory / "SHA256SUMS").read_text().splitlines():
        match = re.fullmatch(r"([0-9a-f]{64})  ([a-z0-9_.-]+)", line)
        require(match and match[2] in names and match[2] not in sums, f"invalid manifest in {directory}")
        sums[match[2]] = match[1]
    require(set(sums) == set(names), f"incomplete manifest in {directory}")
    for name in names:
        path = directory / name
        require(path.stat().st_size > 0 and digest(path) == sums[name], f"checksum mismatch for {path}")
        if name not in IMAGES:
            binary(path)
    return sums


def assemble(dest, images, linux, mac):
    sums = {}
    for directory, names in ((images, IMAGES), (linux, LINUX), (mac, MAC)):
        sums.update(verify(directory, names))
    dest.mkdir()
    for directory, names in ((images, IMAGES), (linux, LINUX), (mac, MAC)):
        for name in names:
            shutil.copyfile(directory / name, dest / name)
            (dest / name).chmod(0o644 if name in IMAGES else 0o755)
    (dest / "SHA256SUMS").write_text("".join(f"{sums[name]}  {name}\n" for name in ALL))
    verify(dest, ALL)


if __name__ == "__main__":
    if len(sys.argv) == 5:
        assemble(*map(Path, sys.argv[1:]))
    elif len(sys.argv) == 2:
        verify(Path(sys.argv[1]), ALL)
    else:
        sys.exit("usage: release-nosctl.py DEST [IMAGES LINUX MACOS]")
