#!/usr/bin/env python3
"""Build the freestanding nosh language on the host without any kernel crates."""

from pathlib import Path
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def main():
    source = ROOT / "src/crates/common/text/nosh-lang/src/lib.rs"
    tests = ROOT / "tests/fuzz/nosh/language.rs"
    rustc = ["rustc", "--edition=2021", "-D", "warnings", "-C", "overflow-checks=on"]
    with tempfile.TemporaryDirectory(prefix="nosh-test.") as work:
        lib = Path(work) / "libnosh_lang.rlib"
        binary = Path(work) / "nosh-test"
        subprocess.run(rustc + ["--crate-type=rlib", "--crate-name=nosh_lang", source, "-o", lib], check=True)
        subprocess.run(rustc + ["--test", tests, "--extern", f"nosh_lang={lib}", "-o", binary], check=True)
        subprocess.run([binary], check=True)


if __name__ == "__main__":
    main()
