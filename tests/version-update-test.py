#!/usr/bin/env python3
"""Exercise bootctl against disposable overlays. Input disks are never written."""
import argparse
import hashlib
import http.server
import os
from pathlib import Path
import selectors
import shutil
import subprocess as sp
import tempfile
import threading
import time

from ovmf import ovmf


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        path = self.server.images.get(self.path)
        if path is None:
            self.send_error(404)
            return
        with path.open("rb") as f:
            self.send_response(200)
            self.send_header("Content-Length", str(path.stat().st_size))
            self.end_headers()
            shutil.copyfileobj(f, self.wfile)


def run(work, args, server):
    disks = []
    code, template = ovmf()
    nvram = work / "vars.fd"
    shutil.copyfile(template, nvram)
    for i, backing in enumerate(args.disks):
        path = work / f"{i}.qcow2"
        fmt = "qcow2" if backing.suffix == ".qcow2" else "raw"
        sp.run(["qemu-img", "create", "-q", "-f", "qcow2", "-F", fmt, "-b", backing.resolve(), path], check=True)
        disks.append(path)

    def boot(name, commands, uefi=False, peer=False):
        print(f"\n{name} {'OVMF' if uefi else 'BIOS'} peer={peer}", flush=True)
        cmd = ["qemu-system-x86_64", "-cpu", "max", "-accel", "tcg", "-m", "1536", "-smp", "4",
               "-nic", "user,model=virtio-net-pci", "-display", "none", "-serial", "stdio", "-monitor", "none", "-no-reboot"]
        if uefi:
            cmd += ["-machine", "q35", "-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={code}",
                    "-drive", f"if=pflash,unit=1,format=raw,file={nvram}"]
        for i, path in enumerate(reversed(disks) if peer else disks):
            cmd += ["-drive", f"file={path},format=qcow2,if=none,id=d{i}",
                    "-device", f"virtio-blk-pci,drive=d{i},disable-legacy=on,bootindex={i+1}"]
        with sp.Popen(cmd, stdin=sp.PIPE, stdout=sp.PIPE) as vm, selectors.DefaultSelector() as sel:
            sel.register(vm.stdout, selectors.EVENT_READ)

            def ask(line="", expect=""):
                if line:
                    vm.stdin.write((line + "\n").encode())
                    vm.stdin.flush()
                start = time.monotonic()
                reply = bytearray()
                while time.monotonic() - start < 180:
                    if not sel.select(timeout=1):
                        continue
                    data = os.read(vm.stdout.fileno(), 65536)
                    if not data:
                        break
                    reply.extend(data)
                    if b"PANIC:" in reply or b"Shell>" in reply:
                        break
                    if reply.endswith(b"\n$") and (line or b"boot: complete" in reply):
                        text = reply.decode(errors="replace").replace("\r", "")
                        if line:
                            print(text.strip("$\n "), flush=True)
                        if expect in text:
                            return text
                        break
                raise RuntimeError(f"{name} {line}: expected {expect!r}, got {reply[-2800:]!r}")

            try:
                ask("", "from md0 (rw)" if len(disks) == 2 else "from vda3 (rw)")
                commands(ask)
                expire = args.expire and name == "trial"
                if expire:
                    ask("deadman", "120 s into the boot")
                    ask("deadman 10", "panic in")
                stop, _ = vm.communicate(input=b"" if expire else b"reboot\n", timeout=90)
                if vm.returncode or (b"PANIC:" in stop) != expire or (expire and b"past its deadline" not in stop):
                    raise RuntimeError(stop[-600:])
            finally:
                if vm.poll() is None:
                    vm.terminate()
                    vm.wait(timeout=10)
        print("PASS", name, flush=True)

    release = args.version
    url = f"http://10.0.2.2:{server.server_port}"
    checksum = hashlib.sha256()
    with args.image.open("rb") as image:
        for data in iter(lambda: image.read(1 << 20), b""):
            checksum.update(data)
    digest = checksum.hexdigest()
    original = []

    def prepare(ask):
        original.append(ask("version", "nos ").splitlines()[1])
        ask("bootctl status", "trial=false")
        ask("write /etc/keep untouched", "wrote")
        ask(f"wget {url}/update.sq /update.sq", "HTTP 200")
        ask("bootctl install /update.sq " + "0" * 64, "bad system image SHA-256")
        # A partial transfer without a published manifest cannot boot.
        ask(f"write /boot/kernel64.{release}.elf.part incomplete", "wrote")
        ask("bootctl try " + release, "cannot open file")
        ask("bootctl install /update.sq " + digest, "installed " + release)
        ask("bootctl install /update.sq " + digest, "version already installed")
        ask("bootctl list", release)
        # Loading a module from the new set into the old kernel is a
        # separate operation. Only the loader's ABI check decides it.
        ask(f"insmod /lib/modules/{release}/hello.ko",
            "another kernel interface" if args.changed_abi else "hello loaded")
        ask("rm /update.sq")
        ask("bootctl try " + release, "armed for one boot")
        ask("bootctl status", "release=factory default=factory")
        ask("version", original[0])

    def trial(ask):
        ask("version", "nos " + release)
        ask("bootctl status", "trial=true")
        ask("cat /VERSION", "version=" + release)
        ask(f"cat /lib/nos/{release}/VERSION", "version=" + release)
        ask("insmod hello", "hello loaded")
        ask("cat /etc/keep", "untouched")

    def retry(ask):
        ask("version", original[0])
        ask("bootctl status", "trial=false")
        ask("bootctl try " + release, "armed for one boot")

    def commit(ask):
        trial(ask)
        ask("bootctl commit", "deadman off")
        ask("bootctl status", "default=" + release)
        ask("bootctl remove " + release, "still in use")
        if args.immediate_rollback:
            ask("rmmod hello", "hello unloaded")
            confirmed(ask)

    def confirmed(ask):
        ask("version", "nos " + release)
        ask("bootctl status", "trial=false")
        ask("insmod /lib/modules/hello.ko", "hello loaded")
        ask("bootctl rollback", "rollback to x")
        ask("bootctl status", "trial=false")
        ask("deadman", "deadman: off")
        ask("cat /VERSION", "version=" + release)

    def fallback(ask):
        ask("version", original[0])
        ask("cat /etc/keep", "untouched")
        ask("bootctl status", "release=factory default=factory")
        ask("bootctl remove " + release, "still in use")
        ask("bootctl factory", "installer kernel selected")
        ask("bootctl remove " + release, "removed " + release)

    boot("install", prepare)
    boot("trial", trial)
    boot("unconfirmed", retry)
    boot("confirm", commit, uefi=True)
    if not args.immediate_rollback:
        boot("other disk", confirmed, uefi=True, peer=True)
    boot("rollback", fallback)
    for path in disks:
        sp.run(["qemu-img", "check", "-q", path], check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--changed-abi", action="store_true", help="the two builds have different module ABIs")
    parser.add_argument("--expire", action="store_true", help="let the first trial expire with a shortened deadline")
    parser.add_argument("--immediate-rollback", action="store_true", help="select rollback right after commit")
    parser.add_argument("image", type=Path)
    parser.add_argument("version")
    parser.add_argument("disks", nargs="+", type=Path)
    opts = parser.parse_args()
    if not 1 <= len(opts.disks) <= 2 or not ovmf():
        parser.error("need one or two disks and OVMF")
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as httpd:
        httpd.images = {"/update.sq": opts.image}
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        try:
            run(Path(tmp), opts, httpd)
        finally:
            httpd.shutdown()
