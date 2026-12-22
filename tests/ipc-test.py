#!/usr/bin/env python3
"""ipcnet between real kernels (plans/ipc.md, I4): two or three nos on a LAN
of tests/hub.py's, each with ipcnet.ko, pinned to one another by keys the
test makes -- and what the channel between hosts promises, held to.

Each VM has one NIC, eth0, on the hub, which answers its DHCP with
10.9.0.<n> and carries everything between the hosts -- dropping, delaying
and cutting it when told -- and relays the test's UDP shell to it past all
of that. kernel.echo runs on every host, a `Cluster` name, and `ipc ping
kernel.echo@<host>` is what is sent between them.

    tests/ipc-test.py                  arm64: HVF on an Apple Silicon Mac, TCG otherwise
    tests/ipc-test.py --arch x86_64    KVM where the host has it, from nos-test.iso
    tests/ipc-test.py --keep           keep the logs and images

Needs a built tree: nos-arm64.img, or for x86-64 an ISO whose command line
has the UDP shell -- `make nos-test.iso TEST_ISO_ARGS=udpshell=9100`, which
--iso may name -- and ipcnet.ko from the same build; openssl, for the hosts'
keys.
"""

import argparse
import importlib.util
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(HERE, file))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


pt = load("pt", "parttest.py")
hubmod = load("hub", "hub.py")

HOSTS = ["a", "b", "c"]
CLUSTER = "0123456789abcdef0123456789abcdef"
SHELL_PORT = 9100
HUB_BASE = 47700
FAILED = []


def check(name, ok, detail=""):
    if not pt.check(name, ok, detail):
        FAILED.append(name)
    return ok


class Shell(pt.Shell):
    """The UDP shell of one VM: its own port."""

    def __init__(self, port, timeout=120):
        super().__init__(timeout)
        self.port = port

    def run(self, cmd):
        self.seq += 1
        body = cmd.encode()
        self.sock.sendto(pt.SHELL_HDR.pack(pt.SHELL_MAGIC, self.seq, 0, 0, len(body), 0) + body,
                         ("127.0.0.1", self.port))
        chunks, last = {}, None
        while True:
            data, _ = self.sock.recvfrom(4096)
            magic, seq, idx, flags, length, _ = pt.SHELL_HDR.unpack(data[:pt.SHELL_HDR.size])
            if magic != pt.SHELL_MAGIC or seq != self.seq:
                continue
            chunks[idx] = data[pt.SHELL_HDR.size:pt.SHELL_HDR.size + length]
            if flags & pt.SHELL_LAST:
                last = idx
            if last is not None and len(chunks) == last + 1:
                out = b"".join(chunks[i] for i in range(last + 1)).decode(errors="replace")
                print("  [%d] $ %s%s" % (self.port, cmd, "".join("\n      " + l for l in out.splitlines())),
                      flush=True)
                return out


def make_key(tmp, name):
    """An EC P-256 key and its certificate, PEM, and the key's fingerprint
    as tls::pinned takes it: the SHA-256 of its SubjectPublicKeyInfo."""
    d = os.path.join(tmp, "keys", name)
    os.makedirs(d)
    key, cert = os.path.join(d, "key.pem"), os.path.join(d, "cert.pem")
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
                    "-nodes", "-keyout", key, "-out", cert, "-subj", "/CN=nos ipcnet " + name, "-days", "3650"],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    pub = subprocess.run(["openssl", "x509", "-in", cert, "-pubkey", "-noout"], check=True, capture_output=True).stdout
    der = subprocess.run(["openssl", "pkey", "-pubin", "-outform", "DER"], input=pub, check=True,
                         capture_output=True).stdout
    import hashlib
    return key, cert, hashlib.sha256(der).hexdigest()


def rootfs(tmp, arch, name, key, peers):
    """A root for host `name`: ipcnet.ko and tlsbench.ko, the key and
    certificate `key` as its own, and hosts.toml naming `peers` -- (name,
    address, fingerprint) each."""
    rootdir = os.path.join(tmp, "root-" + name)
    os.makedirs(os.path.join(rootdir, "etc", "ipc", "tls"))
    for module in ("ipcnet", "tlsbench"):
        ko = pt.module_path(arch, module)
        if not os.path.exists(ko):
            sys.exit("no %s -- build the tree first" % ko)
        shutil.copy(ko, rootdir)
    shutil.copy(key[0], os.path.join(rootdir, "etc", "ipc", "tls", "key.pem"))
    shutil.copy(key[1], os.path.join(rootdir, "etc", "ipc", "tls", "cert.pem"))
    with open(os.path.join(rootdir, "etc", "ipc", "tls", "identity.pem"), "wb") as identity:
        for path in key[:2]:
            with open(path, "rb") as part:
                identity.write(part.read())
    entries = ",\n  ".join('"%s %s %s"' % p for p in peers)
    with open(os.path.join(rootdir, "etc", "ipc", "hosts.toml"), "w") as f:
        f.write('# ipc-test.py\nname = "%s"\ncluster = "%s"\npeers = [\n  %s,\n]\n' % (name, CLUSTER, entries))
    with open(os.path.join(rootdir, "etc", "rc"), "w") as f:
        f.write("# ipc-test.py\ninsmod /ipcnet.ko\nipc echo start\n")
    image = os.path.join(tmp, "root-%s.img" % name)
    subprocess.run([os.path.join(ROOT, "scripts", "mkrootfs.sh"), image, "64", rootdir, "1024"], cwd=ROOT, check=True,
                   stdout=subprocess.DEVNULL)
    return image


def accel_of(arch):
    if arch == "aarch64":
        if platform.system() == "Darwin" and platform.machine() == "arm64":
            return "hvf"
        return "kvm" if os.path.exists("/dev/kvm") and platform.machine() == "aarch64" else "tcg"
    return "kvm" if os.path.exists("/dev/kvm") and platform.machine() in ("x86_64", "AMD64") else "tcg"


def qemu(arch, accel, image, log, hub, i, iso, disks=(), monitor=None):
    """Host i's QEMU: its root `image`, and each of `disks` -- raw images --
    a virtio disk of its own after it, drives more0, more1 and on; with
    `monitor`, QMP on that unix socket (`hmp`)."""
    lan_mac = hub.mac(i)
    more = ["-qmp", "unix:%s,server,nowait" % monitor] if monitor else []
    for k, d in enumerate(disks):
        tag = "more%d" % k
        dev = "virtio-blk-device,drive=%s" % tag if arch == "aarch64" else \
            "virtio-blk-pci,drive=%s,disable-legacy=on,disable-modern=off" % tag
        more += ["-drive", "file=%s,format=raw,id=%s,if=none" % (d, tag), "-device", dev]
    if arch == "aarch64":
        cpu = {"hvf": ["-accel", "hvf", "-cpu", "host"], "kvm": ["-accel", "kvm", "-cpu", "host"]}.get(
            accel, ["-accel", "tcg", "-cpu", "cortex-a72"])
        return ["qemu-system-aarch64", "-M", "virt,gic-version=3", "-smp", "2", "-m", "1024"] + cpu + [
            "-kernel", os.path.join(ROOT, "nos-arm64.img"),
            "-append", "root=auto dhcp=auto udpshell=%d" % SHELL_PORT,
            "-global", "virtio-mmio.force-legacy=false",
            "-drive", "file=%s,format=raw,id=hd0,if=none" % image,
            "-device", "virtio-blk-device,drive=hd0",
            "-device", "virtio-net-device,netdev=lan,mac=%s" % lan_mac,
            "-netdev", hub.netdev(i),
            "-device", "virtio-rng-device",
            "-serial", "file:" + log, "-display", "none"] + more
    cpu = ["-enable-kvm", "-cpu", "host"] if accel == "kvm" else ["-cpu", "max"]
    return ["qemu-system-x86_64", "-display", "none", "-m", "1G", "-smp", "2"] + cpu + [
        "-cdrom", iso, "-serial", "file:" + log,
        "-drive", "file=%s,format=raw,id=drive0,if=none" % image,
        "-device", "virtio-blk-pci,drive=drive0,disable-legacy=on,disable-modern=off",
        "-device", "virtio-net-pci,netdev=lan,mac=%s,disable-legacy=on,disable-modern=off" % lan_mac,
        "-netdev", hub.netdev(i),
        "-device", "virtio-rng-pci"] + more


def hmp(path, command, timeout=30):
    """`command`, a human monitor's, given to QEMU through QMP on the unix
    socket at `path`: what it answered, or None."""
    import json
    import socket
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(path)
    f = s.makefile("rwb")

    def reply():
        while True:
            line = f.readline()
            if not line:
                return None
            msg = json.loads(line)
            if "event" not in msg:
                return msg

    try:
        reply()
        for ask in ({"execute": "qmp_capabilities"},
                    {"execute": "human-monitor-command", "arguments": {"command-line": command}}):
            f.write(json.dumps(ask).encode() + b"\n")
            f.flush()
            got = reply()
        return got.get("return") if got else None
    finally:
        f.close()
        s.close()


PING = re.compile(r"ipc ping: to=\S+ sent=(\d+) answered=(\d+) wrong=(\d+) bounced=(\d+) timeouts=(\d+) "
                  r"errors=(\d+) down=(\w+) reordered=(\d+) min_us=(\d+) p50_us=(\d+) p99_us=(\d+) max_us=(\d+) "
                  r"mb_per_s=(\d+)")


def ping(sh, to, extra=""):
    out = sh.run("ipc ping %s %s" % (to, extra))
    m = PING.search(out)
    if not m:
        return None
    keys = ["sent", "answered", "wrong", "bounced", "timeouts", "errors", "down", "reordered", "min", "p50", "p99",
            "max", "mbs"]
    v = dict(zip(keys, m.groups()))
    return {k: (x == "true" if k == "down" else int(x)) for k, x in v.items()}


def peer_up(sh, name):
    return re.search(r"^\s+%s\s+\S+\s+\S+ -- up " % re.escape(name), sh.run("ipcnet"), re.M) is not None


def wait_for(what, timeout, step=0.5):
    end = time.time() + timeout
    while time.time() < end:
        if what():
            return True
        time.sleep(step)
    return False


def ipcnet_line(sh, name):
    """The `ipcnet` line of the peer `name`, as host `sh` has it."""
    m = re.search(r"^\s+%s\s+.*$" % re.escape(name), sh.run("ipcnet"), re.M)
    return m.group(0) if m else ""


def counter(text, name):
    m = re.search(r"%s[ =](\d+)" % re.escape(name), text)
    return int(m.group(1)) if m else -1


def in_thread(f):
    """`f` run beside the test: its answer, once joined."""
    import threading
    box = {}
    t = threading.Thread(target=lambda: box.setdefault("r", f()), daemon=True)
    t.start()
    return t, box


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--arch", choices=["x86_64", "aarch64"], default="aarch64")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--iso", default=os.path.join(ROOT, "nos-test.iso"),
                    help="x86-64: an ISO whose command line has udpshell=%d" % SHELL_PORT)
    args = ap.parse_args()
    accel = accel_of(args.arch)
    if args.arch == "x86_64" and not os.path.exists(args.iso):
        sys.exit("no %s -- make nos-test.iso TEST_ISO_ARGS=udpshell=%d" % (args.iso, SHELL_PORT))
    tmp = tempfile.mkdtemp(prefix="nos-ipc-")
    print("ipc-test: %s, %s, scratch in %s" % (args.arch, accel, tmp), flush=True)
    keys = {h: make_key(tmp, h) for h in ("a", "b", "c", "c-pinned")}
    ip = hubmod.Hub.ip
    fp = lambda h: keys[h][2]
    # a pins b, and pins c by a key c does not have; c holds b's key and
    # pins a; b pins a alone, so c is a stranger to it
    hosts = [("a", keys["a"], [("b", ip(1), fp("b")), ("c", ip(2), fp("c-pinned"))]),
             ("b", keys["b"], [("a", ip(0), fp("a"))]),
             ("c", keys["b"], [("a", ip(0), fp("a"))])]
    n = len(hosts)
    images = [rootfs(tmp, args.arch, name, key, peers) for name, key, peers in hosts]
    hub = hubmod.Hub(n, HUB_BASE, shell_port=SHELL_PORT).start()
    procs, logs = [], []
    try:
        for i in range(n):
            log = os.path.join(tmp, "serial-%s.log" % HOSTS[i])
            logs.append(log)
            procs.append(subprocess.Popen(qemu(args.arch, accel, images[i], log, hub, i, args.iso), cwd=ROOT,
                                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        for i in range(n):
            if not check("%s boots" % HOSTS[i], pt.wait_log(logs[i], "boot: complete", 300)):
                return 1
        for i in range(n):
            check("%s asks the hub for its address" % HOSTS[i], wait_for(lambda: i in hub.acked, 60))
        time.sleep(1)
        a, b, c = [Shell(hub.shell(i)) for i in range(n)]
        for i, sh in enumerate((a, b, c)):
            # `net` says the address with its prefix length, `ip:10.9.0.1/24`,
            # since a static address could be given one (ip=)
            check("%s has %s from the hub's DHCP" % (HOSTS[i], ip(i)),
                  re.search(r"\bip:%s(/\d+)?\s" % re.escape(ip(i)), sh.run("net")) is not None)
        for sh in (a, b, c):
            sh.run("ipcnet start")

        # -- up, pinned both ways --
        check("a has b up", wait_for(lambda: peer_up(a, "b"), 30, 1))
        check("b has a up", wait_for(lambda: peer_up(b, "a"), 30, 1))
        check("a says so in its log", "ipcnet: b (%s) up" % ip(1) in a.run("dmesg 1000 ipcnet:"))
        r = ping(a, "kernel.echo@b", "count=200 bytes=64")
        check("a's 200 small pings to b's echo all answered, every byte as sent, in order",
              r is not None and r["answered"] == 200 and r["wrong"] == 0 and r["reordered"] == 0, r)
        r = ping(b, "kernel.echo@a", "count=200 bytes=1000 window=8")
        check("and b's to a's, eight in flight", r is not None and r["answered"] == 200 and r["wrong"] == 0
              and r["reordered"] == 0, r)
        r = ping(a, "kernel.echo@b", "count=16 bytes=1048576 window=4 bulk timeout=10000")
        check("a megabyte at a time by the bulk connection, every byte back",
              r is not None and r["answered"] == 16 and r["wrong"] == 0 and r["reordered"] == 0, r)
        def links(out):
            # A link's lines in tcpstat: ipcnet's port at one end or the other
            return [l for l in out.splitlines() if "ESTABLISHED" in l and re.search(r":39240\b", l)]
        out = a.run("tcpstat")
        check("a's links, which it dialed, have their 20 ms floor",
              links(out) and all("floor=20" in l for l in links(out)), out)
        out = b.run("tcpstat")
        check("and b's, a's among them, which b accepted", links(out) and all("floor=20" in l for l in links(out)),
              out)
        check("control and four bulk lanes up on each side",
              len([l for l in links(a.run("tcpstat")) if ip(1) in l]) == 5
              and len([l for l in links(out) if ip(0) in l]) == 5,
              a.run("tcpstat") + "\n" + out)

        # -- bulk lanes cleartext after each pinned TLS handshake --
        def lane_state(x, peer):
            m = re.search(r"^\s+%s\s+\S+\s+(dials|takes)\s+-- up .*plain links (\d+)$" % re.escape(peer),
                          x.run("ipcnet"), re.M)
            return (m.group(1), int(m.group(2))) if m else None

        def four_plain():
            return (lane_state(a, "b") or ("", -1))[1] == 4 and (lane_state(b, "a") or ("", -1))[1] == 4

        def zero_plain():
            return (lane_state(a, "b") or ("", -1))[1] == 0 and (lane_state(b, "a") or ("", -1))[1] == 0

        check("bulk links start in TLS records, plain links 0",
              zero_plain() and ", bulk sealed" in a.run("ipcnet") and ", bulk sealed" in b.run("ipcnet"))
        dm = re.search(r"\s(dials|takes)\s+-- up", ipcnet_line(a, "b"))
        check("a says whether it dials b", dm is not None, ipcnet_line(a, "b"))
        a_dials = dm is not None and dm.group(1) == "dials"
        dialer, taker, peer_of_dialer = (a, b, "b") if a_dials else (b, a, "a")
        check("the dialing host alone can ask cleartext bulk lanes",
              "bulk links cleartext after each pinned TLS handshake" in dialer.run("ipcnet bulk-plain yes")
              and wait_for(four_plain, 60, 1)
              and ", bulk plain" in dialer.run("ipcnet") and ", bulk sealed" in taker.run("ipcnet"),
              (dialer.run("ipcnet"), taker.run("ipcnet")))
        r = ping(dialer, "kernel.echo@%s" % peer_of_dialer, "count=16 bytes=1048576 window=4 bulk timeout=10000")
        check("and megabytes by bulk come back whole over cleartext bulk links",
              r is not None and r["answered"] == 16 and r["wrong"] == 0 and r["reordered"] == 0, r)
        r = ping(dialer, "kernel.echo@%s" % peer_of_dialer, "count=100 bytes=64")
        check("and small pings on the control lane too", r is not None and r["answered"] == 100 and r["wrong"] == 0, r)

        def ups_on(x, peer):
            m = re.search(r"\bups (\d+),", ipcnet_line(x, peer))
            return m.group(1) if m else None

        dname = 'a' if a_dials else 'b'
        ups_before = (ups_on(dialer, peer_of_dialer), ups_on(taker, dname))
        dialer.run("ipcnet bulk-plain yes")
        ups_after = (ups_on(dialer, peer_of_dialer), ups_on(taker, dname))
        check("asking bulk-plain yes again changes no session (no loss of the links up)",
              four_plain() and None not in ups_before and ups_before == ups_after,
              (ups_before, ups_after, dialer.run("ipcnet"), taker.run("ipcnet")))
        check("the stranger c is still not up while bulk links go cleartext", "down:" in ipcnet_line(a, "c"),
              ipcnet_line(a, "c"))

        taker.run("ipcnet bulk-plain yes")
        check("with both hosts bulk-plain, both say bulk plain and all four lanes are plain",
              "cleartext after each pinned TLS handshake" in taker.run("ipcnet bulk-plain yes")
              and wait_for(lambda: four_plain() and ", bulk plain" in a.run("ipcnet")
                           and ", bulk plain" in b.run("ipcnet"), 60, 1),
              (a.run("ipcnet"), b.run("ipcnet")))
        r = ping(b, "kernel.echo@a", "count=16 bytes=1048576 window=4 bulk timeout=10000")
        check("b's bulk megabytes to a whole over cleartext links too",
              r is not None and r["answered"] == 16 and r["wrong"] == 0 and r["reordered"] == 0, r)

        a.run("ipcnet bulk-plain no")
        out_b = b.run("ipcnet bulk-plain no")
        check("ipcnet bulk-plain no back to TLS records on both, plain links 0",
              "sealed in TLS records" in out_b
              and wait_for(lambda: zero_plain() and ", bulk sealed" in a.run("ipcnet")
                           and ", bulk sealed" in b.run("ipcnet"), 60, 1),
              (a.run("ipcnet"), b.run("ipcnet")))
        r = ping(a, "kernel.echo@b", "count=16 bytes=1048576 window=4 bulk timeout=10000")
        check("and bulk megabytes still whole once sealed again",
              r is not None and r["answered"] == 16 and r["wrong"] == 0 and r["reordered"] == 0, r)
        check("five TCP links up between a and b again, no plain fallback needed",
              len([l for l in links(a.run("tcpstat")) if ip(1) in l]) == 5
              and counter(a.run("ipcnet"), "plain fallbacks") == 0
              and counter(b.run("ipcnet"), "plain fallbacks") == 0,
              a.run("ipcnet") + "\n" + a.run("tcpstat"))

        # -- the network benchmark, with and without the pinned session --
        for name, sh in (("a", a), ("b", b)):
            check("tlsbench loads on %s" % name, "loaded" in sh.run("insmod /tlsbench.ko"))
        for raw in (True, False):
            mode = "raw " if raw else ""
            pin_server = "" if raw else " peer=" + fp("a")
            pin_client = "" if raw else " peer=" + fp("b")
            t, box = in_thread(lambda: b.run("tlsbench %slisten mb=1 nic=eth0%s" % (mode, pin_server)))
            time.sleep(1)
            client = a.run("tlsbench %sconnect=%s mb=1 nic=eth0%s" % (mode, ip(1), pin_client))
            t.join()
            server = box["r"]
            what = "raw TCP" if raw else "pinned TLS"
            check("tlsbench: %s both ways, every byte checked" % what,
                  "client sent 1 MB" in client and "server received 1 MB" in server, client + "\n" + server)

        # One-way raw TCP finishes only after the receiving kernel
        # validates the last byte and sends a confirmation.
        check("GRO views enabled", "gro_view=1" in b.run("net gro eth0 view=on"))
        check("GRO flow grouping enabled", "gro_flows=1" in b.run("net gro eth0 flows=on"))
        check("GRO enabled on receiving NIC", "gro=16 " in b.run("net gro eth0 16"))
        t, box = in_thread(lambda: b.run("tlsbench raw oneway pattern listen mb=1 nic=eth0 port=39242"))
        time.sleep(1)
        client = a.run("tlsbench raw oneway pattern connect=%s mb=1 nic=eth0 port=39242 start_ms=1" % ip(1))
        t.join()
        check("one-way raw TCP confirmed by the receiver",
              "client confirmed 1 MB one way" in client and "server verified 1 MB one way" in box["r"],
              client + "\n" + box["r"])

        # Exercise active and passive opens on one port. A rejected
        # option must fail before binding or creating a worker.
        base = "tlsbench raw oneway pattern mb=1 nic=eth0 port=39243 "
        for invalid in ("streams=0", "streams=9", "streams=2 cpu=caller", "streams=2 streams=2"):
            msg = b.run(base + "listen " + invalid)
            check("parallel listener rejects " + invalid,
                  "listening on" not in msg and "streams" in msg, msg)
        t, box = in_thread(lambda: b.run(base + "listen streams=4"))
        time.sleep(1)
        client = a.run(base + "connect=%s streams=4" % ip(1))
        t.join()
        server = box["r"]
        pairs = re.findall(r"stream=(\d+) peer_port=(\d+)", server)
        check("four TCP streams use one listener and distinct client ports",
              "client confirmed 4 streams of 1 MB one way" in client
              and "server verified 4 streams of 1 MB one way" in server
              and [i for i, _ in pairs] == list("0123") and len({p for _, p in pairs}) == 4
              and client.count("peer_port=39243") == 4, client + "\n" + server)
        starts = list(map(int, re.findall(r"tx_start_ns=(\d+)", client)))
        ends = list(map(int, re.findall(r"rx_done_ns=(\d+)", client)))
        check("parallel rate covers the first send through the last confirmation",
              len(starts) == len(ends) == 4 and counter(client, "span_ns") == max(ends) - min(starts)
              and counter(client, "mbps") == 4 * (1 << 20) * 8000 // max(1, max(ends) - min(starts)), client)

        check("GRO views disabled", "gro_view=0" in b.run("net gro eth0 view=off"))
        check("GRO flow grouping disabled", "gro_flows=0" in b.run("net gro eth0 flows=off"))
        check("GRO disabled on receiving NIC", "gro=0 " in b.run("net gro eth0 off"))

        # -- bounces --
        r = ping(a, "nobody@b", "count=3")
        check("a message to a name nobody has there bounced back, Gone",
              r is not None and r["bounced"] == 3 and r["answered"] == 0, r)
        r = ping(a, "kernel.echo@b", "count=200 bytes=262144 window=64 bulk timeout=20000")
        check("messages past b's echo's mailbox bounced back, Full, the rest answered whole",
              r is not None and r["bounced"] > 0 and r["answered"] + r["bounced"] == 200 and r["wrong"] == 0, r)
        out = a.run("ipc")
        check("a counts the bounces", re.search(r"bounced [1-9]", out) is not None, out)

        # -- the wire lossy and late --
        hub.impair(0, 1, loss=13, delay_ms=2, jitter_ms=4)
        r = ping(a, "kernel.echo@b", "count=300 bytes=2000 window=4 timeout=20000")
        check("under 5% loss and a jittered delay, every message answered, whole and in order",
              r is not None and r["answered"] == 300 and r["wrong"] == 0 and r["reordered"] == 0, r)
        r = ping(b, "kernel.echo@a", "count=8 bytes=1048576 window=2 bulk timeout=30000")
        check("and every megabyte too", r is not None and r["answered"] == 8 and r["wrong"] == 0, r)
        hub.impair(0, 1)
        check("the links' retransmissions counted", counter(a.run("tcpstat"), "retx") > 0)

        # -- a cut: lost within 3 s either way, a monitor told, back up after --
        t, box = in_thread(lambda: ping(b, "kernel.echo@a", "count=20000 bytes=64 timeout=20000"))
        time.sleep(1)
        hub.cut(0, 1)
        cut_at = time.time()
        lost = wait_for(lambda: "down:" in ipcnet_line(a, "b") and "down:" in ipcnet_line(b, "a"), 15, 0.25)
        took = time.time() - cut_at
        check("a cut link: both hosts lose each other within 3 s and a margin", lost and took < 5.5,
              "%.1f s" % took)
        t.join(60)
        r = box.get("r")
        check("and the ping running across it ends with its monitor's Down, HostLost",
              r is not None and r["down"] and r["wrong"] == 0, r)
        hub.heal(0, 1)
        check("healed, the two are up again", wait_for(lambda: peer_up(a, "b") and peer_up(b, "a"), 30, 1))
        healed_at = time.time()
        r = ping(a, "kernel.echo@b", "count=50")
        check("and talk again", r is not None and r["answered"] == 50, r)
        # A session up past the ten seconds the kernel reports a join at: its
        # dialer waits it out without joining its links, so nothing says a
        # wait that may never end -- every session up said one every five
        # minutes on the demo stand
        time.sleep(max(0.0, 12 - (time.time() - healed_at)))
        joins = [h.run("dmesg 2000 ipcnet/dial") for h in (a, b)]
        check("a session up past ten seconds is no join the kernel reports",
              all("join: ipcnet/dial" not in out for out in joins), joins)

        # -- strangers --
        line = ipcnet_line(a, "c")
        check("a host whose key is not the one pinned for it is never up", "down:" in line, line)
        out = a.run("ipcnet")
        check("its handshake refused by a, which dials it", counter(out, "handshakes refused") >= 0
              and re.search(r"handshakes refused \d+ in / [1-9]\d* out", out) is not None, out)
        before = counter(b.run("tcpstat"), "refused")
        c.run("wget http://%s:39240/ /x" % ip(1))
        out = b.run("tcpstat")
        check("a stranger's SYNs to b's port dropped there, counted, with no slot taken",
              counter(out, "refused") > before and ":39240 -> %s" % ip(2) not in out, out)
        r = ping(a, "kernel.echo@b", "count=20")
        check("and a and b talk on", r is not None and r["answered"] == 20, r)

        # -- unloaded under traffic, and back --
        t, box = in_thread(lambda: ping(b, "kernel.echo@a", "count=20000 bytes=1000 window=4 timeout=20000"))
        time.sleep(1)
        started = time.time()
        out = a.run("rmmod ipcnet")
        check("rmmod ipcnet under traffic returns promptly", time.time() - started < 15, out)
        t.join(60)
        r = box.get("r")
        check("and the ping across it ends, its monitor told", r is not None and (r["down"] or r["timeouts"] > 0)
              and r["wrong"] == 0, r)
        check("b has a down", wait_for(lambda: "down:" in ipcnet_line(b, "a"), 10, 0.5))
        out = a.run("ipc peers")
        check("a has no router left, and b not up there", "no router" in out
              and re.search(r"^\s+\d+\s+b\s+up", out, re.M) is None, out)
        a.run("insmod /ipcnet.ko")
        a.run("ipcnet start")
        check("loaded again, a and b are up", wait_for(lambda: peer_up(a, "b") and peer_up(b, "a"), 30, 1))
        r = ping(b, "kernel.echo@a", "count=50")
        check("and talk", r is not None and r["answered"] == 50 and r["wrong"] == 0, r)
    finally:
        for p in procs:
            pt.kill(p)
        hub.close()
        text = "".join(open(l, errors="replace").read() for l in logs if os.path.exists(l))
        check("nothing panicked", "PANIC" not in text)
        if args.keep or FAILED:
            print("ipc-test: logs in %s" % tmp)
        else:
            shutil.rmtree(tmp, ignore_errors=True)
    print("ipc-test: %s" % ("FAILED: " + "; ".join(FAILED) if FAILED else "passed"))
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
