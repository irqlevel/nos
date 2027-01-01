#!/usr/bin/env python3
"""Scratch Linux VM worker for cluster-load.py. Fixed operations over COM1."""
import ipaddress
import json
import mmap
import os
import random
import socket
import statistics
import termios
import threading
import time
import traceback
import tty

PORT = 29831
BLOCK = 256 * 1024
SIZE = 128 * 1024**2
PATH = "/var/tmp/nos-load.bin"
SERIAL = os.open("/dev/ttyS0", os.O_RDWR | os.O_NOCTTY)
tty.setraw(SERIAL, termios.TCSANOW)
CLOCK = time.monotonic
BOOT = open("/proc/sys/kernel/random/boot_id").read().strip()
SUBNET = ipaddress.ip_network("10.232.47.0/24")


def emit(tag, **fields):
    data = dict(tag=tag, boot=BOOT, time=time.time(), **fields)
    os.write(SERIAL, ("\nNOSLOAD " + json.dumps(data, separators=(",", ":")) + "\n").encode())


def receive():
    # A peer must finish the stream and get an exact byte count back.
    with socket.create_server(("", PORT)) as server:
        while True:
            conn, peer = server.accept()
            with conn:
                if ipaddress.ip_address(peer[0]) not in SUBNET:
                    continue
                try:
                    conn.settimeout(8)
                    buf = bytearray(BLOCK)
                    count = 0
                    while True:
                        n = conn.recv_into(buf)
                        if not n:
                            break
                        count += n
                    conn.sendall(str(count).encode() + b"\n")
                except OSError:
                    pass


def network(peer, duration, result):
    if ipaddress.ip_address(peer) not in SUBNET:
        raise ValueError("foreign peer")
    with socket.create_connection((peer, PORT), timeout=10) as conn:
        data = os.urandom(BLOCK)
        count = 0
        start = CLOCK()
        while CLOCK() - start < duration:
            conn.sendall(data)
            count += len(data)
        conn.shutdown(socket.SHUT_WR)
        with conn.makefile("rb") as reader:
            ack = int(reader.readline(30))
        if ack != count:
            raise OSError("receiver count mismatch")
        end = CLOCK()
        result.update(tx=count, tcp_s=end-start, mbps=count*8e-6/(end-start),
                      retrans=int.from_bytes(conn.getsockopt(socket.IPPROTO_TCP, socket.TCP_INFO, 104)[100:104], "little"))


def io(op, duration, result):
    # The file belongs to this disposable guest. Every block is populated
    # before measurement. O_DIRECT bypasses the guest page cache.
    buf = mmap.mmap(-1, BLOCK)
    buf[:] = PATTERN
    if op == "init":
        for off in range(0, SIZE, BLOCK):
            if os.pwritev(FD, [buf], off) != BLOCK:
                raise IOError("short prefill")
        os.fdatasync(FD)
        return
    write = op in ("write", "sync4", "mixed")
    sync = op in ("sync4", "mixed")
    small = op in ("read4", "sync4", "mixed")
    size = 4096 if small else BLOCK
    view = memoryview(buf)[:size]
    count = 0
    latency = []
    rng = random.Random(100)
    start = CLOCK()
    while CLOCK() - start < duration:
        offset = (rng.randrange(SIZE//size) if small else count % (SIZE//size)) * size
        t = CLOCK()
        if write:
            n = os.pwritev(FD, [view], offset)
        else:
            n = os.preadv(FD, [view], offset)
        if n != size:
            raise IOError("short IO")
        if sync:
            os.fdatasync(FD)
        latency.append((CLOCK()-t)*1e3)
        count += 1
    if write:
        os.fdatasync(FD)
    elapsed = CLOCK()-start
    # Sample the contents after timing. Mixed traffic uses the same
    # 4 KiB pattern, including after wraps and after a live migration.
    for off in (0, SIZE//2, SIZE-BLOCK):
        if os.preadv(FD, [buf], off) != BLOCK or buf[:] != PATTERN:
            raise IOError("data verification failed")
    latency.sort()
    result.update(io_s=elapsed, ops=count, iops=count/elapsed, mib_s=count*size/elapsed/2**20,
                  p50=statistics.median(latency), p95=latency[int(count*.95)],
                  p99=latency[int(count*.99)], maximum=latency[-1])


def main():
    threading.Thread(target=receive, daemon=True).start()
    emit("ready")
    line = b""
    while True:
        ch = os.read(SERIAL, 1)
        if ch not in (b"\n", b"\r"):
            line = (line + ch)[-160:]
            continue
        parts = line.decode(errors="ignore").split()
        line = b""
        if len(parts) != 6 or parts[0] != "NOSGO":
            continue
        _, tag, op, duration, delay, peer = parts
        try:
            if op == "status":
                emit(tag, status="ready")
                continue
            if op not in ("read", "write", "read4", "sync4", "mixed", "net"):
                raise ValueError("unknown test")
            duration = int(duration)
            delay = int(delay)
            if not (1 <= duration <= 180 and 0 <= delay <= 90000):
                raise ValueError("bad timing")
            time.sleep(delay / 1000)
            result = dict(op=op, start=time.time())
            if op in ("net", "mixed"):
                thread = threading.Thread(target=network, args=(peer, duration, result), daemon=True)
                thread.start()
            if op != "net":
                io(op, duration, result)
            if op in ("net", "mixed"):
                thread.join()
                if not result.get("tx"):
                    raise IOError("network test failed")
            emit(tag, **result)
        except Exception as e:
            emit(tag, error=str(e)[:160])


try:
    FD = os.open(PATH, os.O_CREAT | os.O_RDWR | os.O_DIRECT | os.O_NOFOLLOW, 0o600)
    PATTERN = os.urandom(4096)*(BLOCK//4096)
    io("init", 0, {})
    main()
except Exception:
    emit("startup", error=traceback.format_exc()[-300:])
    raise
