#!/usr/bin/env python3
"""Boot both release disks and read the published ISO and SquashFS inside nos."""
import argparse
import hashlib
import os
from pathlib import Path
import re
import selectors
import shutil
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
ISO = "nos-installer-x86_64.iso"
SYSTEM = "nos-x86_64.squashfs"
FILES = {ISO, SYSTEM, "nos-x86_64.qcow2", "nos-arm64.qcow2"}


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def boot(arch, dist, media, firmware):
    arm = arch == "arm64"
    cmd = (["qemu-system-aarch64", "-machine", "virt,gic-version=3", "-cpu", "cortex-a72",
            "-bios", firmware, "-global", "virtio-mmio.force-legacy=false"] if arm
           else ["qemu-system-x86_64", "-cpu", "max"])
    cmd += ["-accel", "tcg", "-m", "1536", "-smp", "4", "-nic", "none", "-display", "none",
            "-monitor", "none", "-serial", "stdio", "-no-reboot", "-snapshot"]
    disks = [(dist / f"nos-{arch}.qcow2", "qcow2"), (media, "raw")]
    # QEMU hands out virtio-mmio slots in descending address order.
    # U-Boot scans upwards and boots the first device.
    for i, (path, fmt) in enumerate(reversed(disks) if arm else disks):
        device = "virtio-blk-device" if arm else "virtio-blk-pci,disable-legacy=on"
        cmd += ["-drive", f"file={path},if=none,id=d{i},format={fmt},snapshot=on",
                "-device", f"{device},drive=d{i}"]
    with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as vm, selectors.DefaultSelector() as sel:
        sel.register(vm.stdout, selectors.EVENT_READ)

        def ask(line=""):
            if line:
                vm.stdin.write((line + "\n").encode())
                vm.stdin.flush()
            until = time.monotonic() + 300
            log = bytearray()
            while time.monotonic() < until:
                if not sel.select(timeout=1):
                    continue
                chunk = os.read(vm.stdout.fileno(), 65536)
                if not chunk:
                    break
                log.extend(chunk)
                if b"PANIC:" in log or (arm and log.endswith(b"\n=> ")):
                    break
                if log.endswith(b"\n$") and (line or b"boot: complete" in log):
                    return log.decode(errors="replace").replace("\r", "")
            raise RuntimeError(f"{arch} {line}: {log[-1600:]!r}")

        def expect(line, marker):
            reply = ask(line)
            if marker not in reply:
                raise RuntimeError(f"{arch} {line}: expected {marker!r}, got {reply[-1000:]!r}")
            print(f"PASS {arch} {line}", flush=True)

        try:
            log = ask()
            root = re.search(r"mounted ext4 on / from (vd[ab])1 \(rw\)", log)
            if not root:
                raise RuntimeError(f"{arch} failed to mount the QCOW2 root: {log[-2000:]}")
            other = "vdb" if root[1] == "vda" else "vda"
            print(f"PASS {arch} booted from the QCOW2 root {root[1]}1", flush=True)
            ask("mkdir /media")
            expect(f"mount ext4 {other} /media ro", "mounted ext4 on /media (ro)")
            expect("image ls /media/install.iso", "f " + SYSTEM)
            expect("image ls /media/os.sq /lib/modules", "f hello.ko")
            prefix = "/release/arm64" if arm else ""
            module = f"{prefix}/lib/modules/hello.ko"
            expected = ROOT / "out" / ("aarch64" if arm else "x86_64") / "modules/hello.ko"
            expect(f"image extract /media/os.sq {module} /from-image.ko", "image: wrote")
            expect(f"image extract /media/os.sq {module} /from-image.ko", "use a fresh path")
            expect("image extract /media/os.sq /../VERSION /bad", "invalid image path")
            expect("sha256 /from-image.ko", digest(expected))
            expect("insmod /from-image.ko", "loaded")
            if not arm:
                expect(f"image extract /media/install.iso /{SYSTEM} /system.sq", "image: wrote")
                expect("sha256 /system.sq", digest(dist / SYSTEM))
                expect("image extract /media/install.iso /boot/kernel64.elf /from-iso", "image: wrote")
                expect("image extract /system.sq /boot/kernel64.elf /from-sq", "image: wrote")
                for f in ("from-iso", "from-sq"):
                    expect("sha256 /" + f, digest(ROOT / "out/x86_64/image/boot/kernel64.elf"))
            else:
                expect("image extract /media/os.sq /release/arm64/boot/nos-arm64.img /arm-image", "image: wrote")
                expect("sha256 /arm-image", digest(ROOT / "nos-arm64.img"))
        finally:
            if vm.poll() is None:
                vm.terminate()
            vm.wait(timeout=15)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dist", type=Path)
    parser.add_argument("--firmware", default="/usr/lib/u-boot/qemu_arm64/u-boot.bin")
    args = parser.parse_args()
    dist = args.dist.resolve()
    if {p.name for p in dist.iterdir()} != FILES | {"SHA256SUMS"}:
        raise SystemExit("unexpected release file set")
    sums = (dist / "SHA256SUMS").read_text().splitlines()
    if sorted(sums) != sorted(f"{digest(dist / name)}  {name}" for name in FILES):
        raise SystemExit("incorrect release manifest")
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        stage = tmp / "media"
        stage.mkdir()
        shutil.copyfile(dist / ISO, stage / "install.iso")
        shutil.copyfile(dist / SYSTEM, stage / "os.sq")
        media = tmp / "media.raw"
        subprocess.run([ROOT / "scripts/mkrootfs.sh", media, "768", stage],
                       env=dict(os.environ, LABEL="media"), check=True)
        for arch in ("x86_64", "arm64"):
            boot(arch, dist, media, args.firmware)


if __name__ == "__main__":
    main()
