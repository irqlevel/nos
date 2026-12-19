#!/usr/bin/env python3
"""Check the mlx5 command and data structures against known wire bytes."""

from pathlib import Path
import subprocess


ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "out" / "mlx5-test"


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    source = ROOT / "tests" / "fuzz" / "mlx5" / "layout.rs"
    binary = OUT / "layout-test"
    subprocess.run(["rustc", "--edition=2021", "--test", source, "-C", "overflow-checks=on",
                    "-C", "debug-assertions=on", "-o", binary], check=True)
    subprocess.run([binary], check=True)


if __name__ == "__main__":
    main()
