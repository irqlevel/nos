#!/usr/bin/env python3
"""Exercise the tag publisher with real CLI artifacts and small stand-in images."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
STAGE = ROOT / "scripts/stage-release.sh"


def run(*args, ok=True):
    r = subprocess.run([STAGE, *args], capture_output=True)
    assert (r.returncode == 0) == ok, (args, r.stdout, r.stderr)


with tempfile.TemporaryDirectory() as work:
    os.chdir(work)
    for image in ["nos.qcow2", "nos-arm64.qcow2", "nos-installer-x86_64.iso", "nos-x86_64.squashfs"]:
        Path(image).write_text(image)
    run("images")
    for os_name in ("linux", "macos"):
        shutil.copytree(ROOT / "out" / ("nosctl-" + os_name), os_name)
    args = ("images", "linux", "macos")
    for f in Path("linux").glob("nosctl-*"):
        f.chmod(0o644)
    run("--final", "dist", *args)
    assert len(list(Path("dist").iterdir())) == 8
    assert len(Path("dist/SHA256SUMS").read_text().splitlines()) == 7
    assert all(f.stat().st_mode & 0o111 for f in Path("dist").glob("nosctl-*"))
    run("--final", "dist", *args, ok=False)
    for path in ("linux/nosctl-linux-arm64", "macos/nosctl-macos-universal", "images/nos-arm64.qcow2"):
        p = Path(path)
        data = p.read_bytes()
        p.unlink()
        run("--final", "bad", *args, ok=False)
        p.write_bytes(data + b"x")
        run("--final", "bad", *args, ok=False)
        p.write_bytes(data)
        assert not Path("bad").exists()
    sums = Path("linux/SHA256SUMS")
    original = sums.read_bytes()
    sums.write_bytes(original + original)
    run("--final", "duplicate", *args, ok=False)
    sums.write_bytes(original)
    Path("macos/extra").touch()
    run("--final", "extra", *args, ok=False)
    Path("macos/extra").unlink()
    sums.write_bytes(original.replace(b"arm64", b"tmp").replace(b"x86_64", b"arm64").replace(b"tmp", b"x86_64"))
    for name in ("arm64", "x86_64"):
        shutil.copyfile("dist/nosctl-linux-" + ("arm64" if name == "x86_64" else "x86_64"), "linux/nosctl-linux-" + name)
    run("--final", "swapped", *args, ok=False)
print("nosctl release staging OK")
