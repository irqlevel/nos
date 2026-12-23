#!/usr/bin/env python3
"""Compare a separate AHCI partition with a two-member nos mirror under TCG.
Run with a built x86 nos-test.iso (udpshell=9100) and its blkload.ko.
Only temporary QEMU disks are attached. No host disk or server arguments.
"""

import argparse
import csv
import hashlib
import os
from pathlib import Path
import re
import shutil
import socket
from statistics import median
import subprocess
import tempfile
import time
import uuid

import parttest as pt

MIB = 1 << 20
SIZE = 128
RAID_GUID = uuid.UUID("a19d880f-05fc-4d3b-a006-743f0f84911e").bytes_le
DISKS = ("ada1", "md1")
CASES = [(mode, kib, qd, path)
         for kib, qd, path in [(4, 1, "sync"), (4, 8, "aio"), (32, 8, "aio"), (4, 1, "aio")]
         for mode in (("read", "write") if kib == 32 else ("randread", "randwrite"))]


def images(tmp, tree):
    mods = tmp / "modules"
    mods.mkdir()
    shutil.copyfile(tree / "out/x86_64/modules/blkload.ko", mods / "blkload.ko")
    subprocess.run([Path(pt.ROOT) / "scripts/mkrootfs.sh", tmp / "modules.raw", "32", mods],
                   check=True, env=dict(os.environ, LABEL="mods", FSTYPE="ext4"))

    # Both data ranges start at 2 MiB. The members reserve 1 MiB for MD.
    block = os.urandom(MIB)
    paths = [tmp / f"disk{i}.raw" for i in range(3)]
    for i, raw in enumerate(paths):
        pt.gpt_image(raw, size_mb=SIZE + 4, parts=((2048 if i else 4096, (SIZE + 2) * 2048 - 1),),
                     unique=lambda _: uuid.uuid4().bytes_le, disk_guid=uuid.uuid4().bytes_le,
                     marked=False, kind=RAID_GUID if i else pt.LINUX_DATA_GUID)
        with raw.open("r+b", buffering=0) as f:
            f.seek(2 * MIB)
            for _ in range(SIZE):
                f.write(block)
            f.seek((SIZE + 2) * MIB - 4096)
            f.write(bytes(4096))
            os.fsync(f.fileno())
    return paths


def launch(tmp, iso, paths):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", 0))
        pt.SHELL_PORT = sock.getsockname()[1]
    args = ["qemu-system-x86_64", "-machine", "q35", "-accel", "tcg",
            "-cpu", "Westmere,-x2apic,-tsc-deadline,+pdpe1gb", "-smp", "4", "-m", "2048",
            "-no-reboot", "-display", "none", "-monitor", "none", "-serial", "file:serial.log",
            "-drive", f"if=none,id=cd,format=raw,media=cdrom,readonly=on,file={iso}",
            "-device", "ide-cd,drive=cd,bus=ide.2,bootindex=0",
            "-drive", "if=none,id=mod,format=raw,file=modules.raw",
            "-device", "ide-hd,drive=mod,bus=ide.4,rotation_rate=1,serial=MODS",
            "-device", "virtio-rng-pci", "-device", "virtio-net-pci,netdev=n0",
            "-netdev", f"user,id=n0,hostfwd=udp:127.0.0.1:{pt.SHELL_PORT}-:9100"]
    for i, port in enumerate((0, 1, 3)):
        args += ["-drive", f"if=none,id=d{i},file={paths[i].name},format=raw,cache=writeback,rerror=report,werror=report",
                 "-device", f"ide-hd,drive=d{i},bus=ide.{port},rotation_rate=1,serial=PERF{i}"]
    return subprocess.Popen(args, cwd=tmp, stdin=subprocess.DEVNULL)


def prepare(sh, log):
    if not pt.wait_log(log, "boot: complete", 120) or not pt.wait_log(log, "DHCP ip:", 20):
        raise RuntimeError(log.read_text(errors="replace")[-2000:])
    for _ in range(5):
        try:
            disks = sh.run("disks")
            break
        except socket.timeout:
            pass
    else:
        raise RuntimeError("no response from local test VM")
    sh.sock.settimeout(45)
    parts = re.findall(r"(?m)^(ad[a-z]1)\s+264192 sectors", disks)
    if len(parts) != 2 or not re.search(r"(?m)^ada1\s+262144 sectors", disks):
        raise RuntimeError("unexpected AHCI layout")
    if "blkload loaded" not in sh.run("insmod /boot/blkload.ko"):
        raise RuntimeError("build blkload and the test ISO together")
    state = sh.run(f"raid create md1 raid1 {parts[0]} {parts[1]} confirm")
    for _ in range(120):
        if "RAID1 healthy 262144 sectors" in state and state.count("active events") == 2:
            return
        if "Rebuild" not in state:
            break
        time.sleep(2)
        state = sh.run("raid status md1")
    raise RuntimeError("failed to synchronize both members")


def sample(sh, disk, mode, kib, qd, path, seconds, adaptive=False):
    start = time.monotonic()
    options = " aio" if path == "aio" else ""
    if adaptive:
        options += " adaptive"
    out = sh.run(f"blkload {disk} {mode} bs={kib}k qd={qd} secs={seconds}" + options)
    wall = time.monotonic() - start
    speed = re.search(r"(\d+) ios in ([\d.]+) s: (\d+) IOPS, ([\d.]+) MiB/s", out)
    latency = re.search(r"latency us: .*?avg ([\d.]+), p50 ([\d.]+),.*?p99 ([\d.]+),", out)
    flush = re.search(r"flush done in ([\d.]+) ms", out)
    if adaptive and f"adaptive polling, 1..{max(2, 32 // qd)} us" not in out:
        raise RuntimeError(f"unexpected poll limit at depth {qd}: {out}")
    if (not speed or not latency or int(speed[3]) == 0 or float(speed[2]) < seconds - 0.05
            or ("adaptive polling" in out) != adaptive
            or ("through its queue" in out) != (path == "aio") or ("write" in mode and not flush)
            or re.search(r"error|fail", out, re.I)):
        raise RuntimeError(out)
    return dict(mode=mode, KiB=kib, QD=qd, path=path, disk=disk, ios=int(speed[1]), guest_s=float(speed[2]),
                IOPS=int(speed[3]), **{"MiB/s": float(speed[4])}, avg_us=float(latency[1]),
                p50_us=float(latency[2]), p99_us=float(latency[3]), flush_ms=flush[1] if flush else "",
                wall_s=round(wall, 3))


DEEP = [(mode, 4, depth, "aio") for depth in (8, 16, 32) for mode in ("randread", "randwrite")]


def issued(status):
    return int(re.search(r"issued (\d+),", status)[1])


def measure(sh, runs, qd1, pipeline):
    for disk in DISKS:
        for mode in ("randread", "randwrite"):
            sample(sh, disk, mode, 4, 8, "aio", 1)
    if pipeline and "adaptive requires aio" not in sh.run("blkload md1 randread secs=1 adaptive"):
        raise RuntimeError("adaptive polling accepted without aio")
    results = []
    for n in range(runs):
        for i, case in enumerate(DEEP if pipeline else CASES):
            if qd1 and case[2:] != (1, "aio"):
                continue
            labels = ("ada1", "worker", "direct") if qd1 else DISKS
            if pipeline:
                labels = ("ada1", "worker", "direct", "adaptive")
            for label in (labels if (n + i) % 2 == 0 else reversed(labels)):
                disk = label
                if label in ("worker", "direct", "adaptive"):
                    switch = "off" if label == "worker" else "on"
                    state = sh.run(f"raid direct md1 {switch}")
                    if f"direct: {switch}" not in state:
                        raise RuntimeError(state)
                    disk = "md1"
                row = sample(sh, disk, *case, 2, label == "adaptive")
                if pipeline and label != "ada1":
                    after = sh.run("raid status md1")
                    if (issued(after) > issued(state)) != (label != "worker"):
                        raise RuntimeError(f"unexpected dispatch for {label} at {case}: {state} -> {after}")
                row["disk"] = label
                results.append(dict(round=n + 1, **row))
        state = sh.run("raid status md1")
        if "RAID1 healthy" not in state or state.count("active events") != 2:
            raise RuntimeError("mirror degraded during benchmark")
    return results


def checksum(path):
    digest = hashlib.sha256()
    with path.open("rb") as f:
        f.seek(2 * MIB)
        for _ in range(SIZE):
            data = f.read(MIB)
            if len(data) != MIB:
                raise RuntimeError(f"short read from {path}")
            digest.update(data)
    return digest.hexdigest()


def run(tmp, tree, runs, qd1, pipeline):
    paths = images(tmp, tree)
    log = tmp / "serial.log"
    proc = launch(tmp, tree / "nos-test.iso", paths)
    try:
        sh = pt.Shell(timeout=3)
        prepare(sh, log)
        rows = measure(sh, runs, qd1, pipeline)
        sh.sock.settimeout(4)
        try:
            sh.run("poweroff")
        except socket.timeout:
            pass
        if proc.wait(timeout=45) or "PANIC:" in log.read_text(errors="replace"):
            raise RuntimeError("unclean shutdown")
        if checksum(paths[1]) != checksum(paths[2]):
            raise RuntimeError("mirror data mismatch after poweroff")
        return rows
    finally:
        pt.kill(proc)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tree", type=Path, default=Path(pt.ROOT))
    parser.add_argument("--runs", type=int, default=4)
    comparison = parser.add_mutually_exclusive_group()
    comparison.add_argument("--pipeline", action="store_true", help="compare QD8/16/32 dispatch and polling")
    comparison.add_argument("--qd1", action="store_true", help="compare direct and worker I/O in one VM")
    parser.add_argument("--csv", type=Path, help="save individual samples to a new file")
    args = parser.parse_args()
    if args.runs < 1 or (args.csv and args.csv.exists()):
        parser.error("use a positive run count and a new CSV path")
    with tempfile.TemporaryDirectory(prefix="nos-raid-") as tmp:
        rows = run(Path(tmp), args.tree.resolve(), args.runs, args.qd1, args.pipeline)
    if args.csv:
        with args.csv.open("x", newline="") as f:
            writer = csv.DictWriter(f, fieldnames=rows[0].keys())
            writer.writeheader()
            writer.writerows(rows)
    print("Both members match. Median IOPS before final flush")
    if args.pipeline:
        print("operation   QD   single   worker   direct adaptive")
        for mode, _, depth, _ in DEEP:
            rates = [median(r["IOPS"] for r in rows if r["disk"] == d and r["mode"] == mode and r["QD"] == depth)
                     for d in ("ada1", "worker", "direct", "adaptive")]
            print(f"{mode:10} {depth:3}", *(f"{v:8.0f}" for v in rates))
        return
    if args.qd1:
        print("operation   single   worker   direct   speedup   vs single")
        for mode in ("randread", "randwrite"):
            single, worker, direct = [median(r["IOPS"] for r in rows if r["disk"] == d and r["mode"] == mode)
                                      for d in ("ada1", "worker", "direct")]
            print(f"{mode:10} {single:7.0f} {worker:8.0f} {direct:8.0f} {direct/worker:8.2f}x {direct/single-1:+10.1%}")
        return
    print("operation   KiB  QD  path     single    RAID1    change")
    for mode, kib, qd, path in CASES:
        single, mirror = [median(r["IOPS"] for r in rows if r["disk"] == d and r["mode"] == mode
                                 and r["KiB"] == kib and r["QD"] == qd and r["path"] == path) for d in DISKS]
        print(f"{mode:10} {kib:4} {qd:3} {path:5} {single:9.1f} {mirror:8.1f} {mirror / single - 1:+9.1%}")


if __name__ == "__main__":
    main()
