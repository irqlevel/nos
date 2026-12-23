#!/usr/bin/env python3
"""Intel X552 and 82599ES driver host tests: its register map and control bits."""

import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
CASES = os.path.join(HERE, "fuzz", "ixgbe")
OUT = os.path.join(ROOT, "out", "ixgbe-test")


def main():
    os.makedirs(OUT, exist_ok=True)
    for case in ("regs", "rss", "sfp"):
        source = os.path.join(CASES, case + ".rs")
        binary = os.path.join(OUT, case + "-test")
        r = subprocess.run([
            "rustc", "--edition=2021", "--test", source,
            "-C", "overflow-checks=on", "-C", "debug-assertions=on",
            "-o", binary,
        ])
        if r.returncode != 0:
            sys.exit("ixgbe-test: %s did not build" % case)
        r = subprocess.run([binary])
        if r.returncode != 0:
            sys.exit("ixgbe-test: %s failed" % case)
    print("ixgbe-test: passed")


if __name__ == "__main__":
    main()
