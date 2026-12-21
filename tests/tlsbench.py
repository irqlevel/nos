#!/usr/bin/env python3
"""What TLS 1.3 costs this machine's CPUs inside nos (plans/ipc.md, I4).

Boots nos with tlsbench.ko on its root and an /etc/rc that loads it, runs
`tlsbench` and powers off; prints what tlsbench said. tlsbench runs both
pinned ends of `tls::pinned` in one kernel over a pipe in memory, so the
numbers are the CPUs' -- the handshake, and MB/s each way per cipher suite
-- and nothing of a network's.

    tests/tlsbench.py                     x86-64: KVM where the host has it, TCG otherwise
    tests/tlsbench.py --arch aarch64      arm64: HVF on an Apple Silicon Mac, TCG otherwise
    tests/tlsbench.py --mb 64 --suite chacha --cpus 2
    tests/tlsbench.py --network --cpus 4  check raw TCP and worker placement through QEMU

Run on the servers under KVM -- nos as a guest, nothing rebooted -- it says
what their cores give a TLS session with no SSE; under TCG it says nothing
worth quoting. Needs a built tree: nos.iso (x86-64) or nos-arm64.img, and
out/<arch>/modules/tlsbench.ko.
"""

import argparse
import contextlib
import os
import platform
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)


def kvm_usable():
    """Whether QEMU can use KVM here: the device, and a CPU with the extension."""
    if not os.path.exists("/dev/kvm"):
        return False
    try:
        with open("/proc/cpuinfo") as f:
            flags = f.read()
    except OSError:
        return False
    return re.search(r"^flags\s*:.*\b(svm|vmx)\b", flags, re.M) is not None


def rootfs(tmp, arch, rc):
    rootdir = os.path.join(tmp, "rootdir")
    os.makedirs(os.path.join(rootdir, "etc"))
    ko = os.path.join(ROOT, "out", arch, "modules", "tlsbench.ko")
    if not os.path.exists(ko):
        sys.exit("no %s -- build the tree first (make ARCH=%s)" % (ko, arch))
    shutil.copy(ko, rootdir)
    with open(os.path.join(rootdir, "etc", "rc"), "w") as f:
        f.write("# tests/tlsbench.py\n" + "\n".join(rc) + "\n")
    image = os.path.join(tmp, "root.img")
    subprocess.run([os.path.join(ROOT, "scripts", "mkrootfs.sh"), image, "64", rootdir, "1024"],
                   cwd=ROOT, check=True, stdout=subprocess.DEVNULL)
    return image


def argv_x86(image, log, cpus, accel):
    iso = os.path.join(ROOT, "nos.iso")
    if not os.path.exists(iso):
        sys.exit("no nos.iso -- make first")
    argv = ["qemu-system-x86_64", "-display", "none", "-m", "1G", "-smp", str(cpus),
            "-cdrom", iso, "-serial", "file:" + log,
            "-drive", "file=%s,format=raw,id=drive0,if=none" % image,
            "-device", "virtio-blk-pci,drive=drive0,disable-legacy=on,disable-modern=off",
            "-device", "virtio-rng-pci"]
    if accel == "kvm":
        argv += ["-enable-kvm", "-cpu", "host"]
    else:
        argv += ["-cpu", "max"]
    return argv


def argv_arm64(image, log, cpus, accel):
    img = os.path.join(ROOT, "nos-arm64.img")
    if not os.path.exists(img):
        sys.exit("no nos-arm64.img -- make ARCH=aarch64 first")
    cpu = {"hvf": ["-accel", "hvf", "-cpu", "host"], "kvm": ["-accel", "kvm", "-cpu", "host"]}.get(
        accel, ["-accel", "tcg", "-cpu", "cortex-a72"])
    return ["qemu-system-aarch64", "-M", "virt,gic-version=3", "-smp", str(cpus), "-m", "1024"] + cpu + [
        "-kernel", img, "-append", "root=auto",
        "-global", "virtio-mmio.force-legacy=false",
        "-drive", "file=%s,format=raw,id=hd0,if=none" % image,
        "-device", "virtio-blk-device,drive=hd0",
        "-device", "virtio-rng-device",
        "-serial", "file:" + log, "-display", "none"]


def network(args, accel):
    """Use a loopback peer to check the four paths on the same connection size."""
    modes = ["auto", "caller", "any", str(args.cpus - 1)]
    with tempfile.TemporaryDirectory(prefix="nos-tlsbench-net-") as tmp, socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        sock.listen(2)
        port = sock.getsockname()[1]
        run = f"tlsbench raw connect=10.0.2.2 nic=eth0 port={port} mb=1"
        rc = ["insmod /tlsbench.ko", "tlsbench meter=99", "tlsbench meter=30001", "tlsbench meter=200",
              "tlsbench raw listen mb=1025", "tlsbench raw oneway pattern listen mb=1025",
              "tlsbench raw oneway listen mb=131073", run + " cpu=invalid", "tcpstat tx=on"]
        rc += [run if m == "auto" else f"{run} cpu={m}" for m in modes]
        rc += [run + " oneway start_ms=18446744073709551615", run + " oneway start_ms=1", run + " oneway"]
        rc += ["net tx eth0 wait=on", "net tx eth0 unlock=early", "net tx eth0 limit=8",
               run + " oneway pattern", "net tx eth0 wait=off"]
        rc += [run + " oneway pattern streams=2"] * 2
        rc += ["net tx eth0 unlock=off", "net tx eth0 limit=32", "tcpstat tx=off", "rmmod tlsbench", "poweroff"]
        log = os.path.join(tmp, "serial.log")
        image = rootfs(tmp, args.arch, rc)
        build = argv_x86 if args.arch == "x86_64" else argv_arm64
        nic = "virtio-net-pci" if args.arch == "x86_64" else "virtio-net-device"
        argv = build(image, log, args.cpus, accel) + ["-netdev", "user,id=n0", "-device", nic + ",netdev=n0"]
        p = subprocess.Popen(argv, cwd=ROOT, stdout=subprocess.DEVNULL)
        try:
            sock.settimeout(min(args.timeout, 120))
            pattern = bytes((i ^ (i >> 8) ^ (i >> 16) ^ 0xa5) & 255 for i in range(1 << 20))
            for mode in modes + ["oneway", "bad-ack", "pattern"]:
                peer, _ = sock.accept()
                with peer:
                    peer.settimeout(30)
                    left = 1 << 20
                    while left:
                        data = peer.recv(min(65536, left))
                        offset = (1 << 20) - left
                        expected = pattern[offset:offset + len(data)] if mode == "pattern" else b"Z" * len(data)
                        if not data or data != expected:
                            raise RuntimeError(f"bad transfer in {mode}")
                        left -= len(data)
                    if mode in ("oneway", "bad-ack", "pattern"):
                        peer.sendall(b"?" if mode == "bad-ack" else b"K")
                    else:
                        peer.sendall(b"Z" * (1 << 20))
            # Require both connections before acknowledging either.
            # A bad confirmation on just one stream must fail the run,
            # join both workers, and leave the module safe to unload.
            for bad in (False, True):
                with contextlib.ExitStack() as stack:
                    peers = [stack.enter_context(sock.accept()[0]) for _ in range(2)]
                    for peer in peers:
                        peer.settimeout(30)
                        offset = 0
                        while offset < len(pattern):
                            data = peer.recv(min(65536, len(pattern) - offset))
                            if not data or data != pattern[offset:offset + len(data)]:
                                raise RuntimeError("bad parallel stream payload")
                            offset += len(data)
                    peers[0].sendall(b"?" if bad else b"K")
                    peers[1].sendall(b"K")
            p.wait(timeout=45)
            with open(log, errors="replace") as f:
                text = f.read()
            if "wait=1 capacity=256" not in text or "wait=0 capacity=256" not in text:
                raise RuntimeError("TX queue wait controls missing")
            if (text.count("meter is 100 to 30000 ms") != 2 or
                    text.count("large transfers require plain raw oneway") != 2 or
                    "mb is 1 to 131072" not in text):
                raise RuntimeError("missing meter or transfer bounds")
            sample = re.search(rf"meter start=(\d+) end=(\d+) cpus={args.cpus} tasks=\d+ workers=0", text)
            if not sample or int(sample[2]) <= int(sample[1]):
                raise RuntimeError("CPU snapshot unavailable")
            idle = re.findall(r"^idle ([\d ]+)\r?$", text, re.M)
            if len(" ".join(idle).split()) != args.cpus:
                raise RuntimeError("missing per-CPU idle times")
            print("PASS: meter at idle, TX wait controls and 1 MiB offset-dependent pattern")
            if (text.count("client confirmed 1 MB one way") != 2 or "missing transfer confirmation" not in text
                    or "start_ms exceeds" not in text):
                raise RuntimeError("one-way confirmation or start time checks failed")
            print("PASS: one-way transfer, start time limit and invalid confirmation")
            if (text.count("client confirmed 2 streams of 1 MB one way") != 1
                    or text.count("missing transfer confirmation") != 2):
                raise RuntimeError("one bad stream must prevent aggregate success")
            print("PASS: two concurrent streams and partial confirmation failure")
            if "txdiag=1" not in text or "txdiag=0" not in text:
                raise RuntimeError("TX timing controls missing")
            if "unlock=2 limit=8" not in text or not re.search(r"unlock=0 limit=32 moved=0 early=[1-9]", text):
                raise RuntimeError("no early TCP handoff")
            for label in ("send", "build", "queue", "acklock"):
                counts = re.findall(rf"{label}_calls=(\d+) {label}_samples=(\d+)", text)
                if not counts or not 0 < int(counts[-1][1]) <= int(counts[-1][0]):
                    raise RuntimeError((label, counts))
            print("PASS: TX samples for TCP sender, segment build and device queue")
            samples = re.findall(r"rx_cpu=(\d+) rx_end=(\d+) app_cpu=(\d+) app_end=(\d+)", text)
            if ("PANIC" in text or "cpu must be" not in text or "tlsbench unloaded" not in text
                    or text.count("tlsbench: client sent 1 MB") != len(modes) or len(samples) not in (len(modes) + 4, len(modes) + 5)):
                raise RuntimeError("missing rate, CPU, validation or unload")
            for mode, sample in zip(modes, samples):
                if any(int(i) >= args.cpus for i in sample) or (mode.isdigit() and sample[2:] != (mode, mode)):
                    raise RuntimeError((mode, sample))
                print(f"PASS: cpu={mode} RX {sample[:2]} task {sample[2:]}")
        except Exception:
            if os.path.exists(log):
                with open(log, errors="replace") as f:
                    print(f.read()[-2500:])
            raise
        finally:
            if p.poll() is None:
                p.kill()
                p.wait()


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--arch", choices=["x86_64", "aarch64"], default="x86_64")
    ap.add_argument("--network", action="store_true", help="test TCP worker placement with a loopback peer")
    ap.add_argument("--mb", type=int, default=16)
    ap.add_argument("--suite", choices=["all", "aes128", "aes256", "chacha"], default="all")
    ap.add_argument("--cpus", type=int, default=2)
    ap.add_argument("--timeout", type=int, default=1800, help="seconds the whole run may take")
    ap.add_argument("--keep", action="store_true", help="keep the serial log")
    args = ap.parse_args()

    if args.arch == "x86_64":
        accel = "kvm" if kvm_usable() and platform.machine() in ("x86_64", "AMD64") else "tcg"
    elif platform.system() == "Darwin" and platform.machine() == "arm64":
        accel = "hvf"
    elif kvm_usable() and platform.machine() == "aarch64":
        accel = "kvm"
    else:
        accel = "tcg"

    if args.network:
        return network(args, accel)

    cmd = "tlsbench mb=%d suite=%s" % (args.mb, args.suite)
    rc = ["insmod /tlsbench.ko", cmd, "poweroff"]
    tmp = tempfile.mkdtemp(prefix="nos-tlsbench-")
    log = os.path.join(tmp, "serial.log")
    image = rootfs(tmp, args.arch, rc)
    argv = (argv_x86 if args.arch == "x86_64" else argv_arm64)(image, log, args.cpus, accel)
    print("tlsbench.py: %s, %s, %d CPUs: %s" % (args.arch, accel, args.cpus, cmd), flush=True)
    p = subprocess.Popen(argv, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    ok = False
    try:
        end = time.time() + args.timeout
        while time.time() < end and p.poll() is None:
            time.sleep(1)
        if p.poll() is None:
            print("tlsbench.py: no power-off within %d s" % args.timeout)
        text = open(log, errors="replace").read() if os.path.exists(log) else ""
        # What the command printed: from its echo to the next command's
        m = re.search(r"(?ms)^> %s\n(.*?)(?=^> |\Z)" % re.escape(cmd), text)
        if m:
            body = m.group(1).rstrip()
            print(body)
            ok = "MB/s" in body and "tlsbench:" in body and "refused" not in body
        else:
            print("tlsbench.py: the command's output is not in the log")
        if "PANIC" in text:
            print("tlsbench.py: the kernel panicked")
            ok = False
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
        if args.keep or not ok:
            print("log at " + log)
        else:
            shutil.rmtree(tmp, ignore_errors=True)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
