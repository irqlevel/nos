#!/usr/bin/env python3
"""Append the kernel-only update footer after the last ELF transformation."""
import hashlib
from pathlib import Path
import struct
import sys


def stamp(path, abi):
    if len(abi) != 64 or len(bytes.fromhex(abi)) != 32:
        raise ValueError("invalid module ABI")
    data = path.read_bytes()
    if data[:7] != b"\x7fELF\x02\x01\x01" or data[18:20] != b"\x3e\x00":
        raise ValueError("expected an x86-64 kernel ELF")
    if data[-112:-104] == b"NOSBOOT1":
        raise ValueError("kernel already stamped")
    prefix = b"NOSBOOT1" + abi.encode("ascii") + struct.pack("<Q", len(data))
    digest = hashlib.sha256(data)
    digest.update(prefix)
    with path.open("ab") as out:
        out.write(prefix + digest.digest())


if __name__ == "__main__":
    stamp(Path(sys.argv[1]), sys.argv[2])
