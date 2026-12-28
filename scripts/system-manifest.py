#!/usr/bin/env python3
"""Describe the exact system payload inside one x86-64 release SquashFS."""
import hashlib
from pathlib import Path
import struct
import sys


def main(root):
    meta = dict(line.split("=", 1) for line in (root / "VERSION").read_text().splitlines())
    abi = meta["module_abi"]
    records = [f"nos-system-1 {meta['arch']} {meta['version']} {meta['revision']} {abi}"]
    for path in [root / "VERSION", root / "boot/kernel64.elf", *sorted((root / "lib").rglob("*"))]:
        # The versioned deploy module contains the matching recipes. The
        # installer also ships readable copies, outside the closed set of
        # paths recognized by kernels that predate setup.
        if path.is_dir() or path.parent == root / "lib/setup":
            continue
        data = path.read_bytes()
        offset = 0
        if path.parent == root / "lib/modules":
            # ModuleInfo's stable prefix. Record its file offset to let
            # bootctl check each module without loading it into the kernel.
            prefix = struct.pack("<II", 0x4D534F4E, 3) + abi.encode() + path.stem.encode() + b"\0"
            offset = data.index(prefix)
            if data.count(prefix) != 1 or offset + 128 > len(data):
                raise ValueError(f"invalid module descriptor in {path}")
        records.append(f"{hashlib.sha256(data).hexdigest()} {len(data)} {offset} /{path.relative_to(root)}")
    (root / "boot/nos.manifest").write_text("\n".join(records) + "\n", encoding="ascii")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
