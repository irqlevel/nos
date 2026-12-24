#!/usr/bin/env python3
"""Exercise the installer and read-only rescue export on disposable sparse files."""
import os
from pathlib import Path
import runpy
import tempfile
import unittest

mirror = runpy.run_path(str(Path(__file__).resolve().parents[1] / "scripts/nos-mirror.py"))
REGION = 65536
PAGE = 1920 * REGION
GAP = 1024 * 1024
SIZE = 2 * PAGE + REGION


class Mirror(unittest.TestCase):
    def test_roundtrip(self):
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryFile() as a, \
                tempfile.TemporaryFile() as b, tempfile.TemporaryFile() as staging:
            members = [a.fileno(), b.fileno()]
            for i, member in enumerate(members):
                os.ftruncate(member, SIZE + GAP)
                os.pwrite(member, bytes([i + 1]) * 512, GAP + REGION)
            staging.truncate(SIZE)
            for pos in [1, PAGE - 1, PAGE, SIZE - 1]:
                os.pwrite(staging.fileno(), b"x", pos)
            mirror["create"](members, bytes(range(16)), SIZE, GAP, staging.fileno())
            output = Path(tmp) / "backup"
            for i, member in enumerate(members):
                self.assertEqual(os.pread(member, 512, GAP + REGION), bytes([i + 1]) * 512)
                mirror["export"](member, output)
                with output.open("rb") as f:
                    self.assertEqual(f.seek(0, os.SEEK_END), SIZE)
                    self.assertEqual(os.pread(f.fileno(), 512, REGION), bytes(512))
                    self.assertEqual(os.pread(f.fileno(), 4, PAGE - 2), b"\0xx\0")
                    self.assertEqual(os.pread(f.fileno(), 1, SIZE - 1), b"x")
                with self.assertRaises(FileExistsError):
                    mirror["export"](member, output)
                output.unlink()
                os.pwrite(member, bytes(4), 8192 + 512)
                with self.assertRaises(ValueError):
                    mirror["export"](member, output)
                self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
