#!/usr/bin/env python3
"""Boot NOS on KVM with holes in the APIC IDs and with all 256 threads.

Run on a Linux host with enough CPUs and RAM for the guest. Optionally
give the guest a fresh temporary disk for the early kernel log.
With --tcg, check SMT and L3 on a smaller two-socket machine with APIC
holes, without requiring KVM.
"""

import argparse
import os
import re
import select
import subprocess
import sys
import tempfile
import time


def boot(args, cores, tmp):
    half = cores * 2
    count = half * 2
    stride = 1 << (half - 1).bit_length()
    smp = f"{count},sockets=2,cores={cores},threads=2"
    if args.tcg:
        cache = "on" if cores > 1 else "off"
        model = f"max,vendor=GenuineIntel,l3-cache={cache},topoext=off"
        cmd = [args.qemu, "-machine", "q35,accel=tcg", "-cpu", args.cpu or model]
    else:
        cmd = [args.qemu, "-machine", "q35,accel=kvm,kernel-irqchip=split",
               "-device", "intel-iommu,intremap=on,eim=on", "-cpu", args.cpu or "host,+x2apic"]
    cmd += ["-m", "6G", "-smp", smp, "-nic", "none", "-display", "none",
           "-vga", "none", "-monitor", "none", "-serial", "stdio", "-no-reboot",
           "-cdrom", args.iso, "-boot", "d"]
    for node in range(2):
        cmd.extend(["-object", f"memory-backend-ram,id=m{node},size=3G",
                    "-numa", f"node,nodeid={node},cpus={node * half}-{(node + 1) * half - 1},memdev=m{node}"])
    if args.bios:
        cmd.extend(["-bios", args.bios])
    if args.data:
        cmd.extend(["-L", args.data])
    if args.user:
        cmd.extend(["-run-with", "user=" + args.user])
    if args.disklog_tool:
        area = os.path.join(tmp, "log.img")
        with open(area, "xb") as disk:
            disk.truncate(128 * 1024 * 1024)
        subprocess.run([sys.executable, args.disklog_tool, "format", area], check=True)
        cmd.extend(["-drive", f"file={area},format=raw,if=none,id=dl",
                    "-device", "virtio-blk-pci,drive=dl"])
    log = f"{args.log}-{count}.log"
    print(f"Booting {smp}, serial output in {log}", flush=True)
    with open(log, "wb") as stream, subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as vm:
        output = bytearray()

        def expect(pattern, timeout=30):
            start = time.monotonic()
            while time.monotonic() - start < timeout:
                if b"PANIC:" in output:
                    raise RuntimeError(f"kernel panic in {log}")
                match = re.search(pattern.encode(), output)
                if match:
                    return match
                if select.select([vm.stdout], [], [], 1)[0]:
                    data = os.read(vm.stdout.fileno(), 65536)
                    if not data:
                        break
                    stream.write(data)
                    stream.flush()
                    output.extend(data)
            raise RuntimeError(f"missing {pattern!r} in {log}")

        def send(command):
            vm.stdin.write((command + "\r").encode())
            vm.stdin.flush()

        try:
            expect("boot: complete", 150)
            expect(f"Cpus started, {count} running")
            expect(f"frame selftest: passed on cpus 0x{(1 << count) - 1:x}")
            time.sleep(2)
            send("lscpu")
            expect(f"cpus {count} running, id mask 0x{(1 << count) - 1:X}, bsp 0")
            for cpu in range(count):
                apic = (cpu // half) * stride + cpu % half
                expect(rf"cpu {cpu} apic {apic} node {cpu // half}\b")
            send("lscpu topology")
            for cpu in range(count):
                first = cpu - cpu % 2
                node = cpu // half
                row = expect(rf"cpu {cpu} node {node} threads {first},{first + 1} l3 ([0-9,-]+|none)\r?\n")
                if args.tcg and not args.cpu:
                    expected = f"{node * half}-{(node + 1) * half - 1}".encode() if cores > 1 else b"none"
                    if row[1] != expected:
                        raise RuntimeError(f"CPU {cpu}: L3 {row[1]!r}, expected {expected!r}")
            for cpu in sorted({i for i in [63, 64, 127, 128, 191, 192, 255, count - 1] if i < count}):
                send(f"sched probe cpu={cpu} spinners=1 ms=100")
                match = expect(rf"sched probe: cpu {cpu}, 1 spinners, 100 ms: (\d+) signals, (\d+) answered")
                if not int(match[2]) or int(match[1]) != int(match[2]):
                    raise RuntimeError(f"CPU {cpu} missed a probe signal")
            if args.disklog_tool:
                send("disklog")
                expect("failures 0, dropped 0 lines and 0 bytes, full 0, off 0")
            print(f"PASS: {count} CPUs, APIC IDs through {stride + half - 1}, both nodes and pinned tasks", flush=True)
        finally:
            vm.terminate()
            try:
                vm.wait(10)
            except subprocess.TimeoutExpired:
                vm.kill()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--iso", default="nos.iso")
    parser.add_argument("--cpu")
    parser.add_argument("--tcg", action="store_true", help="small two-socket machines with SMT, with and without L3")
    parser.add_argument("--log", default="many-cpus")
    parser.add_argument("--bios")
    parser.add_argument("--data")
    parser.add_argument("--user")
    parser.add_argument("--disklog-tool", help="path to disklog.py for an ISO with disklog=on")
    options = parser.parse_args()
    sizes = [24, 64]
    if options.tcg:
        sizes = [3] if options.cpu else [3, 1]
    for cores_per_socket in sizes:
        with tempfile.TemporaryDirectory(prefix="nos-many-") as directory:
            boot(options, cores_per_socket, directory)
