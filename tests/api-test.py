#!/usr/bin/env python3
"""api-test: the host API module (modules/mgmt/api) and nosctl, end to end.

nos boots under QEMU with api.ko, modtest.ko and sshd.ko on its root, an
api.toml that listens on eth0 (on x86-64, on hv0 at the same time), and two
clients' keys in /etc/api/clients. An independent OpenSSL fixture also
makes a third key, a stranger's. Set NOSCTL_BIN to test the native client
against the guest as well. On x86-64, also set NOSCTL_SHARD_ROUNDS to
time that many transfers across two local Raft groups. The wire fixture checks

  - the host's key, made on the first start, is the one `api status` and
    `api cert` print, and the one the connection shows: pinned, a host with
    another key is refused before a request is sent;
  - a stranger, and a client with no certificate, are refused in the TLS
    handshake: the API counts them, and its count of requests parsed does
    not move -- no byte of theirs reached the HTTP parser;
  - a reader calls reads, and is refused (403) an action, a job and a cancel,
    and is shown no method but reads; an admin calls all of them, and every
    one that changes something is a line of the audit log;
  - a job of modtest's runs to its end through the API, its log and result
    read back; another is cancelled, and says so;
  - a descriptor comes with an ETag, and a request with it is a 304; an
    unknown route is a 404, a method a route does not take a 405, parameters
    that are not JSON a 400, a body past the limit a 413;
  - the stream: metrics within a second, and an action's audit line in the
    log channel as it is logged;
  - the limits: a fifth connection of one key is let go after its handshake,
    a ninth connection reset at the door, and with two handshakes going the
    third reset at once -- the two let go when their time is up; a
    connection that says nothing for its idle time is let go;
  - sshd answers while the API holds all eight;
  - a client taken off the list is refused its next request on a connection
    it holds, and its next handshake; put back, it is let in again;
  - no slot of the API's port is left in TIME-WAIT: the clients close first;
  - rmmod api with a stream, a request's connection and a handshake under
    way unloads at once, and leaves no slot of the port;
  - what a handshake costs, and how deep the connection's task went in it,
    are printed;
  - api enroll adds the panel as a client and in api.toml's allowlist, then
    reports the host to the test's panel over TLS pinned by its key: the
    callback's one-time token, name, API address and host key read, a repeat
    changing nothing, a panel showing another key refused.

On x86-64, where the guests are, hv.ko is loaded too, and its vm provider
taken through the API (vm_checks): a VM of hvboot -- which, given no disk,
says so and powers the guest off -- started as a job, found stopped, its
console read and streamed, a reader's typing at it refused, an admin's
refused for a VM that does not run, and stopped; a VM made of an image the
test serves, cloned, the clone deleted; a local `/images` file listed and
made a VM without a download, its source kept and a path outside the library
refused; a protected VM's delete refused
without force; a Windows image downloaded and started by one job, CloudHv
with Hyper-V in its vm.toml and no cloud-init disk; and a create of an image
served slowly cancelled midway, nothing of it left behind. Its fw provider, the host's firewalls (fw_checks):
listed to a reader, default among them, a change refused it; one made, a rule
added and one hv would not take refused by its field, a VM put on it -- its
vm.toml, its row -- the firewall then refused its delete for the VM naming
it, and deleted once the VM is put back; default never deleted. And the
management panel (panel_checks): /etc/rc's
`api panel create`, given a password's hash, the test's image and a bundle
the test serves, has the vm provider make the panel's VM and start it -- the
highest port of the switch its own, nos's 39233 forwarded to its 443,
protected, judged by its firewall `panel`, which lets in nothing but its 443
-- and lets its key in as an admin and its address in on hv0. Once
nos is powered off, its root read: the VM's user-data is cloud-config whose
seed names the API on hv0 and its key, the password's hash and a key and
certificate that pair -- the certificate's key the one let in -- and whose
certificate as a server pairs with its key too, both taken by OpenSSL in a
TLS handshake; it fetches the bundle by its URL and holds it to its SHA-256;
and api.toml has the address in allow_hv0, every line it had kept. Booted
again from that root, /etc/rc's `api panel create` makes nothing and starts
the panel's VM, as it does at every boot after the first.

    tests/api-test.py [--arch aarch64|x86_64] [--tcg]

arm64 is the whole of it, over the UDP shell. `--arch x86_64` is the short
form: nos.iso, a root whose /etc/rc loads the modules and starts the API, the
host's key read off the serial log, and what needs no shell. Exit code 0:
every check held; 1: one did not.
"""
import argparse
import importlib.machinery
import importlib.util
import json
import os
import platform
import re
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)


def load(name, path):
    loader = importlib.machinery.SourceFileLoader(name, path)
    spec = importlib.util.spec_from_loader(name, loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


pt = load("pt", os.path.join(HERE, "parttest.py"))
nc = load("nosctl", os.path.join(ROOT, "tests", "nosctl_fixture.py"))

PORT = 39234
SSH_HOST_PORT = 2222
IDLE_SECS = 10
HANDSHAKE_S = 10
MAX_CONNECTIONS = 8
MAX_PER_KEY = 4


def keys(tmp):
    """The admin's, the reader's and the stranger's keys, and their fingerprints."""
    out = {}
    for name in ("admin", "reader", "stranger"):
        nc.keygen(name, tmp)
        crt, key = os.path.join(tmp, name + ".crt"), os.path.join(tmp, name + ".key")
        out[name] = (crt, key, nc.fingerprint(nc.pem_cert(crt)))
    return out


# The images the vm provider's create downloads (x86-64): a raw disk -- a
# partition table's signature and random bytes -- and one served slowly, a
# chunk at a time, for a create to be cancelled while it downloads.
RAW_SIZE = 2 * 1024 * 1024
SLOW_SIZE = 64 * 1024 * 1024
SLOW_CHUNK = 64 * 1024
SLOW_PAUSE = 0.05
# hvboot, as `make hvboot` builds it: the kernel of the VM the test starts.
HVBOOT = os.path.join(ROOT, "out", "x86_64", "hvboot")
# CloudHv, the firmware the Windows create starts.
CLOUDHV = os.path.join(ROOT, "build", "image", "CLOUDHV.fd")
# What /etc/rc does for the vm checks: hv loaded and on, and a VM of hvboot.
VM_RC = "insmod /hv.ko\nhv on\nhv create t1 /lib/hvboot mem=64\n"
# The management panel's VM: the highest port of the switch, its address,
# and what /etc/rc makes it with -- the test's raw image as its disk, the
# test's stand-in for a bundle, 64 MiB.
PANEL_PORT = 127  # hv::net::MAX_PORTS - 1
PANEL_IP = "10.0.100.%d" % (PANEL_PORT + 2)
HV0_IP = "10.0.100.1"
PANEL_RC = "api panel create image=%sraw.img bundle=%sbundle.tar.gz sha256=%s memory=64\n"


def rootfs(tmp, arch, k, rc, panel=None):
    """The root's image; `panel`, on x86-64, (the password's hash, the line
    of /etc/rc that makes the panel)."""
    rootdir = os.path.join(tmp, "rootdir")
    os.makedirs(os.path.join(rootdir, "etc", "api"))
    if panel:
        with open(os.path.join(rootdir, "etc", "api", "panel.pass"), "w") as f:
            f.write(panel[0] + "\n")
    for m in ("api", "modtest", "sshd"):
        shutil.copy(pt.module_path(arch, m), rootdir)
    registry = ""
    if arch == "x86_64" and os.environ.get("NOSCTL_BIN"):
        # A real one-member registry for the native placement path.
        for m in ("ipcnet", "cluster", "vnet", "nbs-mds", "rdb", "control"):
            shutil.copy(pt.module_path(arch, m), rootdir)
        os.makedirs(os.path.join(rootdir, "etc", "ipc"))
        with open(os.path.join(rootdir, "etc", "ipc", "hosts.toml"), "w") as f:
            f.write('name = "compute"\ncluster = "%s"\npeers = []\n' % os.urandom(16).hex())
        registry = "insmod /ipcnet.ko\nipcnet start\ninsmod /cluster.ko\ninsmod /vnet.ko\ninsmod /nbs-mds.ko\ninsmod /rdb.ko db=control db=extra db=restored\ninsmod /control.ko\n"
    if arch == "x86_64":
        shutil.copy(pt.module_path(arch, "hv"), rootdir)
        os.makedirs(os.path.join(rootdir, "lib"))
        shutil.copy(HVBOOT, os.path.join(rootdir, "lib", "hvboot"))
        if os.environ.get("NOSCTL_BIN"):
            with open(os.path.join(rootdir, "lib", "pulse"), "wb") as f:
                f.write(load("hvb", os.path.join(HERE, "hvboot-test.py")).pulse_guest())
        shutil.copy(CLOUDHV, os.path.join(rootdir, "lib", "CLOUDHV.fd"))
        os.makedirs(os.path.join(rootdir, "images"))
        shutil.copy(os.path.join(tmp, "www", "raw.img"), os.path.join(rootdir, "images", "raw.img"))
    listeners = '["eth0", "hv0"]' if arch == "x86_64" else '["eth0"]'
    with open(os.path.join(rootdir, "etc", "api", "api.toml"), "w") as f:
        f.write("# api-test.py\nport = %d\nlisten = %s\nidle_secs = %d\nmax_connections = %d\n"
                "max_per_key = %d\nmax_handshakes = 2\n" % (PORT, listeners, IDLE_SECS, MAX_CONNECTIONS, MAX_PER_KEY))
    with open(os.path.join(rootdir, "etc", "api", "clients"), "w") as f:
        f.write("%s admin admin\n%s read reader\n" % (k["admin"][2], k["reader"][2]))
    if rc:
        with open(os.path.join(rootdir, "etc", "rc"), "w") as f:
            f.write("# api-test.py\ninsmod /modtest.ko\ninsmod /api.ko\napi start\n"
                    + registry + (VM_RC if arch == "x86_64" else "") + (panel[1] if panel else ""))
    image = os.path.join(tmp, "root.img")
    subprocess.run([os.path.join(ROOT, "scripts", "mkrootfs.sh"), image, "64", rootdir, "1024"], cwd=ROOT, check=True,
                   stdout=subprocess.DEVNULL)
    return image


def client(k, who, pin):
    crt, key, _ = k[who]
    return nc.Api("127.0.0.1", PORT, crt, key, pin, timeout=20)


def status(k, pin):
    """api.status, through the API itself, as the admin."""
    a = client(k, "admin", pin)
    try:
        s, _, body = a.request("POST", "/v1/call/api/status")
        return body if s == 200 else {}
    finally:
        a.close()


def tls_refused(crt, key):
    """A handshake with this certificate -- or none -- that the host refuses:
    the error, or None if it let the client in."""
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_3
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    if crt:
        ctx.load_cert_chain(crt, key)
    raw = socket.create_connection(("127.0.0.1", PORT), timeout=20)
    try:
        s = ctx.wrap_socket(raw, server_hostname="nos")
        # TLS 1.3: the refusal of the client's certificate comes after the
        # client's Finished, with the first read
        s.sendall(b"GET /v1/host HTTP/1.1\r\nHost: nos\r\n\r\n")
        data = s.recv(1024)
        s.close()
        return None if data else "closed"
    except (ssl.SSLError, OSError) as e:
        return str(e)
    finally:
        raw.close()


def tcp_state(k, pin):
    """The API's port's TCP slots, through the API: net.tcp, a read."""
    a = client(k, "reader", pin)
    try:
        s, _, body = a.request("POST", "/v1/call/net/tcp")
        return [c for c in body.get("connections", []) if c.get("local_port") == PORT] if s == 200 else None
    finally:
        a.close()


def common(k, pin, arch, sh=None):
    """What both forms check."""
    st0 = status(k, pin)
    pt.check("the API says what it serves through its own provider", st0.get("serving") is True and
             st0.get("key") == pin, st0)

    a = client(k, "admin", pin)
    s, _, host = a.request("GET", "/v1/host")
    pt.check("GET /v1/host: the host, and who asks", s == 200 and host.get("arch") == arch and
             host.get("client") == {"name": "admin", "role": "admin"} and host.get("key") == pin, (s, host))
    # The host's order, not its client's: OpenSSL asks for AES-256-GCM first
    # in TLS 1.3, which the kernel runs at half ChaCha20-Poly1305's speed
    # (docs/tls.md)
    suite = a.sock.cipher()[0] if a.sock is not None else None
    pt.check("the host holds a client that asks for AES-GCM first to ChaCha20-Poly1305, its own first",
             suite == "TLS_CHACHA20_POLY1305_SHA256", suite)
    a.close()

    binary = os.environ.get("NOSCTL_BIN")
    if binary:
        cli = [binary, "--cert", k["admin"][0], "--key", k["admin"][1], "--pin", pin]
        got = subprocess.check_output(cli + ["host"], timeout=35)
        pt.check("native nosctl with a pre-existing client identity", json.loads(got)["id"] == host["id"], got)
        get = lambda: json.loads(subprocess.check_output(cli + ["call", "system", "info"], timeout=35))
        info = get()
        pt.check("system.info has a stable boot ID", len(info.get("boot_id", "")) == 16 and
                 get()["boot_id"] == info["boot_id"], info)
        got = json.loads(subprocess.check_output(cli + ["start", "modtest", "nap"], timeout=35))
        end = json.loads(subprocess.check_output(cli + ["wait", str(got["id"])], timeout=35))
        pt.check("native nosctl starts and follows a real job", end.get("status") == "ok", end)
        before = status(k, pin)
        wrong = subprocess.run(cli[:-1] + ["00" * 32, "host"], capture_output=True, timeout=35)
        after = status(k, pin)
        pt.check("native nosctl refuses a bad pin before HTTP", wrong.returncode == 2 and
                 after["requests"] == before["requests"] + 1, wrong.stderr)

    # Refused before HTTP: the request count moves by the status calls alone
    before = status(k, pin)
    why = tls_refused(k["stranger"][0], k["stranger"][1])
    why_none = tls_refused(None, None)
    after = status(k, pin)
    pt.check("a stranger's key is refused in the handshake", why is not None, why)
    pt.check("and so is a client with no certificate", why_none is not None, why_none)
    pt.check("both counted refused, one as an unknown key",
             after.get("refused", 0) - before.get("refused", 0) == 2 and
             after.get("unknown_key", 0) - before.get("unknown_key", 0) == 1, (before, after))
    pt.check("and no request of theirs was parsed: the count moved by one, the status call's",
             after.get("requests", 0) - before.get("requests", 0) == 1, (before.get("requests"), after.get("requests")))

    bad = nc.Api("127.0.0.1", PORT, k["admin"][0], k["admin"][1], "00" * 32, timeout=20)
    try:
        bad.request("GET", "/v1/host")
        pinned = False
    except ssl.SSLError:
        pinned = True
    bad.close()
    pt.check("a host showing a key other than the pinned one is refused by the test client", pinned)

    r = client(k, "reader", pin)
    s, _, _ = r.request("POST", "/v1/call/system/memory")
    pt.check("a reader calls a read", s == 200, s)
    s, _, body = r.request("POST", "/v1/call/system/set_log_level", {"level": 1})
    pt.check("and is refused an action: 403", s == 403 and body.get("error", {}).get("code") == "forbidden", (s, body))
    s, _, body = r.request("POST", "/v1/jobs/modtest/nap")
    pt.check("and a job: 403", s == 403, (s, body))
    s, _, body = r.request("POST", "/v1/jobs/1/cancel")
    pt.check("and a cancel: 403", s == 403, (s, body))
    s, _, body = r.request("GET", "/v1/providers")
    methods = [m["name"] for p in body.get("providers", []) for m in p["methods"]]
    pt.check("and is shown the reads alone", s == 200 and "memory" in methods and "power_off" not in methods and
             "set_nice" not in methods, methods)
    r.close()

    a = client(k, "admin", pin)
    s, _, body = a.request("POST", "/v1/call/system/set_log_level", {"level": 1})
    pt.check("an admin calls an action", s == 200 and body == {"log_level": 1}, (s, body))
    action = "/v1/call/system/set_log_level"
    boot = a.request("POST", "/v1/call/system/info", {})[2]["boot_id"]
    for field, guard in (("expected", dict(expected=2)), ("boot_id", dict(boot_id="different"))):
        s, _, body = a.request("POST", action, dict(level=3, **guard))
        pt.check("log level rejects stale " + field, s == 409, (s, body))
    s, _, body = a.request("POST", action, dict(level=2, expected=1, boot_id=boot))
    pt.check("conditional update preserves the expected boot", s == 200 and body == {"log_level": 2}, (s, body))
    s, _, body = a.request("POST", action, dict(level=1, expected=2, boot_id=boot))
    pt.check("restore log level", s == 200 and body == {"log_level": 1}, (s, body))
    s, _, body = a.request("GET", "/v1/providers")
    methods = [m["name"] for p in body.get("providers", []) for m in p["methods"]]
    pt.check("and is shown every method", "power_off" in methods and "nap" in methods, methods)

    # A job, to its end
    s, _, body = a.request("POST", "/v1/jobs/modtest/nap")
    job = body.get("id") if s == 202 else None
    pt.check("a job started: 202 and its number", job is not None, (s, body))
    rec = {}
    for _ in range(100):
        s, _, rec = a.request("GET", "/v1/jobs/%d" % job)
        if rec.get("state") == "done":
            break
        time.sleep(0.1)
    pt.check("run to its end, its result and log read back", rec.get("status") == "ok" and
             rec.get("result") == {"napped": True} and any("napping" in n["text"] for n in rec.get("notes", [])), rec)
    s, _, body = a.request("POST", "/v1/jobs/modtest/wait")
    wait = body.get("id")
    for _ in range(50):
        s, _, rec = a.request("GET", "/v1/jobs/%d" % wait)
        if rec.get("state") == "running":
            break
        time.sleep(0.1)
    s, _, _ = a.request("POST", "/v1/jobs/%d/cancel" % wait)
    for _ in range(50):
        _, _, rec = a.request("GET", "/v1/jobs/%d" % wait)
        if rec.get("state") == "done":
            break
        time.sleep(0.1)
    pt.check("a job told to stop says it was", s == 200 and rec.get("status") == "cancelled", (s, rec))
    s, _, body = a.request("POST", "/v1/call/modtest/nap")
    pt.check("a job called as a call: 409", s == 409 and body.get("error", {}).get("code") == "kind", (s, body))

    # Descriptors and the HTTP edges
    s, h, _ = a.request("GET", "/v1/providers/system")
    tag = h.get("etag")
    s2, _, _ = a.request("GET", "/v1/providers/system", headers={"If-None-Match": tag})
    pt.check("a descriptor with its ETag, and a 304 for it", s == 200 and tag and s2 == 304, (s, tag, s2))
    s, _, _ = a.request("GET", "/v1/nothing")
    pt.check("an unknown route: 404", s == 404, s)
    s, h, _ = a.request("PUT", "/v1/host")
    pt.check("a method a route does not take: 405, and what it does", s == 405 and h.get("allow") == "GET", (s, h))
    s, _, body = a.request("POST", "/v1/call/system/set_log_level", b"{level: 1")
    pt.check("parameters that are not JSON: 400", s == 400 and body.get("error", {}).get("code") == "invalid", (s, body))
    s, h, body = a.request("POST", "/v1/call/system/info", b"x" * (70 * 1024))
    pt.check("a body past the limit: 413 too_large, and the connection closed",
             s == 413 and body.get("error", {}).get("code") == "too_large" and h.get("connection") == "close", (s, h, body))
    a.close()

    # The stream
    st = client(k, "reader", pin)
    st.stream("?channels=metrics,log")
    first = st.message()
    pt.check("the stream's metrics come", first and first.get("channel") == "metrics" and
             first.get("cpus") and first.get("memory") and first.get("interfaces"), first)
    act = client(k, "admin", pin)
    act.request("POST", "/v1/call/system/set_log_level", {"level": 1})
    act.close()
    seen = False
    end = time.time() + 10
    while time.time() < end and not seen:
        m = st.message()
        if m and m.get("channel") == "log":
            seen = any("call system.set_log_level" in l["text"] for l in m["data"]["lines"])
    pt.check("and the log: an action's audit line, as it is logged", seen)
    st.say_goodbye()
    st.close()

    # The limits
    held = []
    for _ in range(MAX_PER_KEY):
        c = client(k, "admin", pin)
        c.request("GET", "/v1/host")
        held.append(c)
    fifth = client(k, "admin", pin)
    b0 = status_via(held[0])
    try:
        fifth.request("GET", "/v1/host")
        let_in = True
    except (OSError, ssl.SSLError, ConnectionError, ValueError):
        let_in = False
    fifth.close()
    b1 = status_via(held[0])
    pt.check("a fifth connection of one key is let go after its handshake", not let_in and
             b1.get("busy", 0) > b0.get("busy", 0), (b0.get("busy"), b1.get("busy")))
    for _ in range(MAX_CONNECTIONS - MAX_PER_KEY):
        c = client(k, "reader", pin)
        c.request("GET", "/v1/host")
        held.append(c)
    ninth = tls_refused(k["reader"][0], k["reader"][1])
    b2 = status_via(held[0])
    pt.check("a ninth connection is reset at the door", ninth is not None and b2.get("busy", 0) > b1.get("busy", 0),
             (ninth, b1.get("busy"), b2.get("busy")))
    if sh is not None:
        banner = b""
        try:
            s = socket.create_connection(("127.0.0.1", SSH_HOST_PORT), timeout=15)
            banner = s.recv(64)
            s.close()
        except OSError as e:
            banner = str(e).encode()
        pt.check("sshd answers while the API holds all eight", banner.startswith(b"SSH-2.0-"), banner)
    for c in held:
        c.close()
    time.sleep(1)

    # Two handshakes going: a third is reset at once; the two let go in time
    silent = [socket.create_connection(("127.0.0.1", PORT), timeout=30) for _ in range(2)]
    time.sleep(0.5)
    third = socket.create_connection(("127.0.0.1", PORT), timeout=5)
    try:
        third.settimeout(5)
        got = third.recv(16)
        reset = got == b""
    except (ConnectionResetError, OSError):
        reset = True
    third.close()
    pt.check("with two handshakes going, a third is reset at once", reset)
    t0 = time.time()
    ended = 0
    for s in silent:
        try:
            s.settimeout(HANDSHAKE_S + 10)
            s.recv(16)
        except OSError:
            pass
        ended += 1
        s.close()
    pt.check("and the two silent ones are let go when the handshake's time is up",
             ended == 2 and time.time() - t0 <= HANDSHAKE_S + 8, round(time.time() - t0, 1))

    # Idle
    idle = client(k, "reader", pin)
    idle.request("GET", "/v1/host")
    t0 = time.time()
    try:
        idle.sock.settimeout(IDLE_SECS + 15)
        got = idle.sock.recv(16)
        went = got == b""
    except (OSError, ssl.SSLError):
        went = True
    pt.check("a connection that says nothing for its idle time is let go", went and
             IDLE_SECS - 1 <= time.time() - t0 <= IDLE_SECS + 10, round(time.time() - t0, 1))
    idle.close()

    time.sleep(2)
    left = tcp_state(k, pin)
    waits = [c for c in (left or []) if c.get("state") == "TIME_WAIT"]
    pt.check("no slot of the API's port is in TIME-WAIT: the clients closed first", left is not None and not waits,
             left)

    st = status(k, pin)
    hs = st.get("handshakes", {})
    print("  (handshakes: %d, mean %d us, slowest %d us)" % (hs.get("count", 0), hs.get("mean_us", 0), hs.get("max_us", 0)))
    pt.check("the API took, refused and let go what it should, and counted it", st.get("accepted", 0) > 10, st)


def status_via(c):
    s, _, body = c.request("POST", "/v1/call/api/status")
    return body if s == 200 else {}


def qemu_arm64(tcg, image, log):
    hvf = platform.system() == "Darwin" and platform.machine() == "arm64" and not tcg
    accel = ["-accel", "hvf", "-cpu", "host"] if hvf else ["-accel", "tcg", "-cpu", "cortex-a72"]
    return ["qemu-system-aarch64", "-M", "virt,gic-version=3", "-smp", "4", "-m", "1024"] + accel + [
        "-kernel", os.path.join(ROOT, "nos-arm64.img"),
        "-append", "root=auto dhcp=auto udpshell=%d" % pt.SHELL_PORT,
        "-global", "virtio-mmio.force-legacy=false",
        "-drive", "file=%s,format=raw,id=hd0,if=none" % image, "-device", "virtio-blk-device,drive=hd0",
        "-device", "virtio-net-device,netdev=n0",
        "-netdev", "user,id=n0,hostfwd=udp::%d-:%d,hostfwd=tcp::%d-:%d,hostfwd=tcp::%d-:22" % (
            pt.SHELL_PORT, pt.SHELL_PORT, PORT, PORT, SSH_HOST_PORT),
        "-serial", "file:" + log, "-display", "none"]


def stop(p):
    if p.poll() is None:
        p.terminate()
        try:
            p.wait(10)
        except subprocess.TimeoutExpired:
            p.kill()


def arm64(args, tmp, k):
    image = rootfs(tmp, "aarch64", k, rc=False)
    log = os.path.join(tmp, "serial.log")
    p = subprocess.Popen(qemu_arm64(args.tcg, image, log), cwd=ROOT, stdout=subprocess.DEVNULL,
                         stderr=subprocess.DEVNULL)
    try:
        if not pt.check("boots", pt.wait_log(log, "boot: complete", 300)):
            return
        time.sleep(10)
        sh = pt.Shell()
        sh.sock.settimeout(60)
        out = sh.run("insmod /api.ko")
        pt.check("api.ko loads", "loaded" in out, out)
        out = sh.run("api start")
        found = re.search(r"host key ([0-9a-f]{64})", out)
        if not pt.check("api start serves, its host key made", "serving port %d on eth0" % PORT in out and found, out):
            return
        pin = found.group(1)
        out = sh.run("api cert")
        pem = re.search(r"-----BEGIN CERTIFICATE-----.*?-----END CERTIFICATE-----", out, re.S)
        der = ssl.PEM_cert_to_DER_cert(pem.group(0)) if pem else b""
        pt.check("api cert prints the certificate whose key it says", pem and nc.fingerprint(der) == pin and pin in out,
                 out[-300:])
        out = sh.run("api start")
        pt.check("a second start is refused", "already" in out, out)
        out = sh.run("insmod /modtest.ko")
        out = sh.run("insmod /sshd.ko") + sh.run("sshd start")
        pt.check("sshd starts beside it", "listening on port 22" in out, out)
        # The listener binds within its second's look for the interface
        for _ in range(20):
            if "eth0: listening" in sh.run("api"):
                break
            time.sleep(0.5)

        common(k, pin, "aarch64", sh)
        enrollment_checks(sh, k, pin)

        out = sh.run("cat /etc/api/audit.log")
        pt.check("the audit log has the admin's action, the job started and the cancel",
                 "admin 10.0.2.2 call system.set_log_level ok" in out and "start modtest.nap ok" in out and
                 "cancel job" in out, out[-600:])

        # A client taken off the list, and put back
        r = client(k, "reader", pin)
        s, _, _ = r.request("GET", "/v1/host")
        out = sh.run("api client del reader")
        pt.check("api client del takes a key off the list", "let in no more" in out, out)
        s2, _, body = r.request("GET", "/v1/host")
        pt.check("its next request on a connection it holds: 403 forbidden, and closed",
                 s == 200 and s2 == 403 and body.get("error", {}).get("code") == "forbidden", (s, s2, body))
        r.close()
        pt.check("and its next handshake is refused", tls_refused(k["reader"][0], k["reader"][1]) is not None)
        out = sh.run("api client add reader read %s" % k["reader"][2])
        r = client(k, "reader", pin)
        s, _, _ = r.request("GET", "/v1/host")
        r.close()
        pt.check("put back, it is let in again", s == 200, (s, out))

        # The stack, and the unload under open connections
        st = client(k, "reader", pin)
        st.stream("?channels=metrics")
        st.message()
        out = sh.run("stacks")
        depth = re.search(r"task \d+ (\d+) (\d+) api/conn", out)
        if depth:
            print("  (a connection's task: %s of its %s stack bytes, handshake and stream)" % depth.groups())
        pt.check("the connection's task's stack is read", depth is not None, out[-400:])
        held = client(k, "admin", pin)
        held.request("GET", "/v1/host")
        silent = socket.create_connection(("127.0.0.1", PORT), timeout=30)
        time.sleep(0.5)
        t0 = time.time()
        out = sh.run("rmmod api")
        took = time.time() - t0
        silent.close()
        pt.check("rmmod api, with a stream, a connection and a handshake under way, unloads", "unloaded" in out, out)
        pt.check("at once: the handshake's ten seconds are not waited out", took < 4, round(took, 1))
        try:
            gone = st.message() is None
        except (OSError, ssl.SSLError, ConnectionError):
            gone = True
        st.close()
        held.close()
        pt.check("and the stream's client sees it end", gone)
        time.sleep(2)
        out = sh.run("mgmt call net tcp")
        pt.check("and no slot of the API's port is left", ('"local_port":%d' % PORT) not in out, out)
        pt.check("nothing panicked", "PANIC" not in open(log, errors="replace").read())
    finally:
        stop(p)


def enrollment_checks(sh, k, pin):
    """The one-command enrollment, with the panel as a pinned TLS peer."""
    import http.server
    import threading
    import urllib.parse

    requests = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append(urllib.parse.urlsplit(self.path))
            body = b'{"ok":true}\n'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    panel = k["stranger"]
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_3
    ctx.load_cert_chain(panel[0], panel[1])
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.socket = ctx.wrap_socket(server.socket, server_side=True)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    token = "ab" * 32
    command = "api enroll 10.0.2.2:%d %s %s node-b" % (server.server_address[1], panel[2], token)
    try:
        sh.sock.settimeout(120)
        out = sh.run(command)
        pt.check("api enroll adds the host to the panel by its pinned callback", "node-b enrolled" in out, out)
        pt.check("the callback carries the one-time token, the name, the API address and the host's key",
                 len(requests) == 1 and requests[0].path == "/api/enroll" and
                 dict(urllib.parse.parse_qsl(requests[0].query)) == {
                     "token": token, "name": "node-b", "url": "10.0.2.15:%d" % PORT, "pin": pin,
                 }, [r.geturl() for r in requests] + [out])
        toml = sh.run("cat /etc/api/api.toml")
        pt.check("enrollment keeps api.toml's lines and allows the panel's address alone on eth0",
                 toml.startswith("# api-test.py") and 'allow_eth0 = ["10.0.2.2"]' in toml and
                 'listen = ["eth0"]' in toml, toml)
        clients = sh.run("api clients")
        pt.check("the panel's key is an admin client once",
                 clients.count("admin panel-%s" % panel[2][:8]) == 1, clients)
        out = sh.run(command)
        pt.check("the same enrollment is idempotent", "node-b enrolled" in out and
                 sh.run("cat /etc/api/api.toml") == toml and
                 sh.run("api clients").count("admin panel-%s" % panel[2][:8]) == 1, out)
        pt.check("and it may report the host again without adding anything", len(requests) == 2, len(requests))
        out = sh.run("api enroll 10.0.2.2:%d %s %s node-c" % (server.server_address[1], k["admin"][2], token))
        pt.check("a panel showing a key other than the pinned one is refused", "TLS handshake was refused" in out and
                 len(requests) == 2, out)
    finally:
        server.shutdown()
        server.server_close()


def image_server(tmp):
    """A web server on the test machine, which QEMU's user network puts at
    10.0.2.2 for nos: the raw disk as a file, and /slow.img written a chunk
    at a time. The server, and its port."""
    import functools
    import http.server
    import random
    import threading

    www = os.path.join(tmp, "www")
    os.makedirs(www)
    raw = bytearray(random.Random(7).randbytes(RAW_SIZE))
    raw[510:512] = b"\x55\xaa"
    with open(os.path.join(www, "raw.img"), "wb") as f:
        f.write(raw)
    # What the panel's VM would fetch: no bundle, but bytes it is held to
    with open(os.path.join(www, "bundle.tar.gz"), "wb") as f:
        f.write(random.Random(8).randbytes(4096))

    class Handler(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path != "/slow.img":
                return super().do_GET()
            self.send_response(200)
            self.send_header("Content-Length", str(SLOW_SIZE))
            self.end_headers()
            chunk = bytes(SLOW_CHUNK)
            try:
                for _ in range(SLOW_SIZE // SLOW_CHUNK):
                    self.wfile.write(chunk)
                    time.sleep(SLOW_PAUSE)
            except OSError:
                pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Handler, directory=www))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, server.server_address[1]


def vm_job(a, method, params, timeout=300):
    """A job of the vm provider's started and followed to its end: its
    starting answer, and its record once done (None if it never was)."""
    s, _, body = a.request("POST", "/v1/jobs/vm/%s" % method, params)
    if s != 202:
        return (s, body), None
    end = time.time() + timeout
    while time.time() < end:
        _, _, rec = a.request("GET", "/v1/jobs/%d" % body["id"])
        if rec.get("state") == "done":
            return (s, body), rec
        time.sleep(0.5)
    return (s, body), None


def vm_get(a, name):
    s, _, body = a.request("POST", "/v1/call/vm/get", {"name": name})
    return s, body


def vm_checks(k, pin, port):
    """The vm provider through the API (x86-64): what the module's docstring
    says of it."""
    a = client(k, "admin", pin)
    r = client(k, "reader", pin)
    url = "http://10.0.2.2:%d/" % port

    s, _, d = a.request("GET", "/v1/providers/vm")
    pt.check("the vm provider is on the bus, its descriptor served", s == 200 and d.get("provider") == "vm", (s, d))
    s, _, body = r.request("GET", "/v1/providers")
    vm = [p for p in body.get("providers", []) if p.get("name") == "vm"] if s == 200 else []
    methods = {m["name"]: m.get("kind") for m in vm[0]["methods"]} if vm else {}
    pt.check("a reader is shown its reads alone", "list" in methods and "console_read" in methods
             and all(kind == "read" for kind in methods.values()), (s, methods))
    s, _, listed = r.request("POST", "/v1/call/vm/list")
    t1 = [v for v in listed.get("vms", []) if v.get("name") == "t1"] if s == 200 else []
    pt.check("the reader lists the vms: t1, off", t1 and t1[0].get("state") == "off" and t1[0].get("folder") is True,
             (s, listed))
    s, _, library = r.request("POST", "/v1/call/vm/local_images")
    local = {i.get("path"): i for i in library.get("images", [])} if s == 200 else {}
    pt.check("a reader lists the local image library by name, path and size",
             local.get("/images/raw.img", {}).get("name") == "raw.img"
             and local.get("/images/raw.img", {}).get("size_bytes") == RAW_SIZE, (s, library))

    dims = {"memory_mib": 64, "cpus": 1}
    s, _, clock = r.request("POST", "/v1/call/vm/host")
    pt.check("the host reports its calibrated clock and scaling capability",
             s == 200 and clock.get("tsc_hz", 0) > 0 and isinstance(clock.get("tsc_scaling"), bool), clock)
    s, _, models = r.request("POST", "/v1/call/vm/cpu_models")
    names = {row["name"]: row for row in models.get("models", [])}
    pt.check("the VM descriptor and host list the same models, with host available", s == 200 and
             "IvyBridge" in names and set(names) == set(d["methods"]["create"]["params"]["cpu_model"]["values"])
             and names["host"]["available"] and all(row["available"] or row["reason"] for row in names.values()), models)
    for fields in (dict(cpu_model="unknown"), dict(cpu_model="IceLake-Server", amx=True),
                   dict(cpu_model="host", tsc_hz=2600000000), dict(cpu_model="IvyBridge", tsc_hz=0),
                   dict(cpu_model="IvyBridge", avx2=True), dict(cpu_model="IvyBridge", sha=True),
                   dict(cpu_model="host", avx2=False, avx512=True)):
        s, _, reply = r.request("POST", "/v1/call/vm/capacity", dict(dims, **fields))
        pt.check("CPU filter refuses invalid profile " + str(fields), s == 400, (s,reply))
    started, rejected = vm_job(a, "create", dict(dims, name="badcpu", url=url+"raw.img", cpu_model="unknown"))
    pt.check("create rejects an unknown CPU before downloading", (rejected or {}).get("status") == "invalid" and
             not any(n.get("text", "").startswith("download:") for n in rejected.get("notes", []))
             and vm_get(a, "badcpu")[0] == 404, (started,rejected))
    probe = dict(dims, name="fit", file="/images/raw.img")
    s, _, fast = r.request("POST", "/v1/call/vm/capacity", dims)
    pt.check("compute filter only checks CPU, RAM and slots", s == 200 and fast.get("available_cpus", 0) >= 1 and
             fast.get("required_bytes") == 64 << 20 and fast["free_bytes"] >= fast["required_bytes"] and
             fast["vms_listed"] < fast["vms_max"] and "disk_free_bytes" not in fast, (s, fast))
    s, _, full = r.request("POST", "/v1/call/vm/capacity", probe)
    pt.check("shortlist checks the image and the VM folder filesystem without creating", s == 200 and
             full.get("folder") == "/vms/fit" and full["disk_free_bytes"] >= full["disk_required_bytes"] >= RAW_SIZE
             and not full["estimated"] and vm_get(a, "fit")[0] == 404, (s, full))
    for override in ({"cpus": 3}, {"memory_mib": 2048}, {"node": 42}, {"file": "/images/missing.img"},
                     {"size_bytes": 1 << 34}, {"network": "vnet:missing"}, {"onto": "dev:missing"}):
        s, _, err = r.request("POST", "/v1/call/vm/capacity", dict(probe, **override))
        pt.check("placement refuses %s" % override, s in (400, 409), (s, err))
    started, refused = vm_job(a, "create", dict(probe, check_capacity=True, memory_mib=2048))
    pt.check("job rechecks capacity before creating a folder", (refused or {}).get("status") == "conflict" and
             vm_get(a, "fit")[0] == 404, (started, refused))

    # The host's PCI functions as VMs are given them: none here -- DMA is
    # not translated (no iommu=on) -- each said so, and a function put on a
    # vm.toml refused, saying why
    s, _, body = r.request("POST", "/v1/call/vm/pci")
    fns = body.get("functions", []) if s == 200 else []
    pt.check("the reader lists the host's PCI functions, each as it would be given: none, DMA not translated",
             fns and all({"address", "id", "class", "state", "group", "reset", "interrupts", "refused"} <= set(f)
                         and f.get("refused") == "DMA is not translated -- boot with iommu=on" for f in fns),
             (s, body))
    first = fns[0].get("address", "00:00.0") if fns else "00:00.0"
    s, _, body = a.request("POST", "/v1/call/vm/pci_attach", {"name": "t1", "address": first})
    pt.check("a function put on t1's vm.toml is refused, saying why: 409",
             s == 409 and "DMA is not translated" in json.dumps(body), (s, body))
    s, _, body = a.request("POST", "/v1/call/vm/pci_detach", {"name": "t1", "address": "01:00.0"})
    pt.check("and one its vm.toml does not name taken off it is refused", s == 409 and "names no function" in json.dumps(body),
             (s, body))

    started, rec = vm_job(a, "start", {"name": "t1"})
    pt.check("t1 started as a job, which ends ok with its number", rec is not None and rec.get("status") == "ok"
             and isinstance(rec.get("result", {}).get("id"), int), (started, rec))
    pt.check("the job's log says it started", rec is not None
             and any("started on" in n.get("text", "") for n in rec.get("notes", [])), rec)
    stopped = None
    end = time.time() + 120
    while time.time() < end:
        s, got = vm_get(a, "t1")
        if s == 200 and got.get("vm", {}).get("state") == "stopped":
            stopped = got
            break
        time.sleep(1)
    pt.check("hvboot, given no disk, turns the guest off: t1 is found stopped", stopped is not None,
             vm_get(a, "t1"))

    s, _, page = r.request("POST", "/v1/call/vm/console_read", {"name": "t1"})
    pt.check("its console read by a reader: hvboot's lines, from where the ring begins",
             s == 200 and "hvboot" in page.get("text", "") and page.get("from") == 0
             and page.get("next") == page.get("total"), (s, page))
    s, _, body = r.request("POST", "/v1/call/vm/console_write", {"name": "t1", "text": "x"})
    pt.check("a reader may not type at it: 403", s == 403, (s, body))

    r.close()
    r.stream("?channels=console&vm=t1")
    msg = r.message()
    pt.check("the reader's stream of t1's console: what it printed, hvboot's lines among it",
             msg is not None and msg.get("channel") == "console" and "hvboot" in msg.get("data", {}).get("text", ""),
             msg)
    r.type("x")
    msg = r.message()
    pt.check("and what the reader types is refused", msg is not None and msg.get("refused") == "forbidden", msg)
    r.say_goodbye()
    r.close()
    a.close()
    a.stream("?channels=console&vm=t1")
    first = a.message()
    a.type("x")
    msg = a.message()
    pt.check("an admin's typing at a vm that does not run is refused, saying why",
             first is not None and msg is not None and msg.get("refused") == "conflict", (first, msg))
    a.say_goodbye()
    a.close()

    t1_uuid = (stopped or {}).get("vm", {}).get("uuid")
    pt.check("the live instance has its SMBIOS UUID", bool(t1_uuid), t1_uuid)
    started, rec = vm_job(a, "stop", {"name": "t1", "expected_uuid": t1_uuid})
    pt.check("t1 stopped -- taken off the list -- as a job", rec is not None and rec.get("status") == "ok", (started, rec))
    s, got = vm_get(a, "t1")
    pt.check("and off", s == 200 and got.get("vm", {}).get("state") == "off", got)

    started, rec = vm_job(a, "create", {"name": "c1", "url": url + "raw.img", "memory_mib": 256})
    pt.check("c1 made of a raw image the test serves", rec is not None and rec.get("status") == "ok"
             and rec.get("result", {}).get("disk_bytes") == RAW_SIZE, (started, rec))
    pt.check("its download in the job's log", rec is not None
             and any(n.get("text", "").startswith("download:") for n in rec.get("notes", [])), rec)
    s, got = vm_get(a, "c1")
    disks = {d.get("file"): d for d in got.get("disks", [])} if s == 200 else {}
    pt.check("its disks: the image and the seed", disks.get("disk.raw", {}).get("size_bytes") == RAW_SIZE
             and disks.get("seed.iso", {}).get("read_only") is True, got)

    started, rec = vm_job(a, "clone", {"name": "c1", "to": "c2"})
    copied = (rec or {}).get("result", {}).get("copied", [])
    pt.check("c1 cloned to c2, its disk copied and its seed made anew", rec is not None and rec.get("status") == "ok"
             and rec["result"].get("seed") is True and len(copied) == 1
             and copied[0].get("size_bytes") == RAW_SIZE and copied[0].get("written_bytes") <= RAW_SIZE,
             (started, rec))
    s, _, rows = a.request("POST", "/v1/call/vm/list")
    uuid = next(v.get("uuid") for v in rows["vms"] if v["name"] == "c2")
    check_uuid = vm_get(a, "c2")[1].get("config", {}).get("uuid")
    pt.check("list and get agree on the clone identity", uuid == check_uuid, rows)
    started, rec = vm_job(a, "delete", {"name": "c2", "expected_uuid": "different"})
    pt.check("a stale delete cannot remove the VM", (rec or {}).get("status") == "conflict", rec)
    started, rec = vm_job(a, "delete", {"name": "c2", **({"expected_uuid": uuid} if uuid else {})})
    pt.check("c2 deleted", rec is not None and rec.get("status") == "ok", (started, rec))
    s, got = vm_get(a, "c2")
    pt.check("and gone", s == 404, (s, got))

    s, _, body = a.request("POST", "/v1/call/vm/config_set",
                           {"name": "c1", "text": 'kernel = "/lib/hvboot"\nnet = true\nprotected = true\n'})
    pt.check("c1 made protected through its vm.toml", s == 200 and body.get("changed") is True, (s, body))
    started, rec = vm_job(a, "delete", {"name": "c1"})
    pt.check("a protected vm's delete refused without force", rec is not None and rec.get("status") == "conflict",
             (started, rec))
    started, rec = vm_job(a, "delete", {"name": "c1", "force": True})
    pt.check("and done with it", rec is not None and rec.get("status") == "ok", (started, rec))

    if binary := os.environ.get("NOSCTL_BIN"):
        cli = [binary, "--cert", k["admin"][0], "--key", k["admin"][1], "--pin", pin,
               "--timeout", "90", "vm"]
        create = cli + ["create", "cli1", "--file", "/images/raw.img", "--memory", "64MiB",
                        "--cpu-model", "host", "--avx2", "off", "--no-aes"]
        created = json.loads(subprocess.check_output(create, timeout=100))
        _, _, configured = r.request("POST", "/v1/call/vm/config_get", {"name":"cli1"})
        pt.check("native create saves the CPU model and masks", all(k in configured.get("text", "") for k in
                 ('model = "host"', "avx2 = false", "aes = false")), configured)
        before = vm_get(a, "cli1")[1].get("vm", {}).get("uuid")
        duplicate = subprocess.run(create, timeout=100, capture_output=True)
        rows = json.loads(subprocess.check_output(cli + ["list", "-o", "json"], timeout=100))
        after = [v.get("uuid") for v in rows["vms"] if v["name"] == "cli1"]
        pt.check("native create and inventory, duplicate leaves the same VM", created["status"] == "ok" and
                 duplicate.returncode == 1 and created["result"]["uuid"] == before and after == [before], (created, duplicate, after))
        deleted = json.loads(subprocess.check_output(cli + ["delete", "cli1"], timeout=100))
        pt.check("native delete of the temporary VM", deleted["status"] == "ok", deleted)
    started, rec = vm_job(a, "create", {"name": "local1", "file": "/images/raw.img", "memory_mib": 64,
                                          "check_capacity": True})
    pt.check("a VM made of a file in the local image library, without a download",
             rec is not None and rec.get("status") == "ok" and rec.get("result", {}).get("disk_bytes") == RAW_SIZE
             and not any(n.get("text", "").startswith("download:") for n in rec.get("notes", [])), (started, rec))
    s, got = vm_get(a, "local1")
    disks = {d.get("file"): d for d in got.get("disks", [])} if s == 200 else {}
    pt.check("its disk and seed are in its own folder", disks.get("disk.raw", {}).get("size_bytes") == RAW_SIZE
             and disks.get("seed.iso", {}).get("read_only") is True, got)
    s, _, library = a.request("POST", "/v1/call/vm/local_images")
    pt.check("the source is still in the library after a raw create", s == 200
             and any(i.get("path") == "/images/raw.img" and i.get("size_bytes") == RAW_SIZE
                     for i in library.get("images", [])), (s, library))
    started, rec = vm_job(a, "delete", {"name": "local1"})
    pt.check("and the local VM deleted", rec is not None and rec.get("status") == "ok", (started, rec))
    started, rec = vm_job(a, "create", {"name": "escape", "file": "/images/../vms/t1/disk.raw"})
    pt.check("a local source outside /images is refused by its field", rec is not None
             and rec.get("status") == "invalid" and rec.get("result", {}).get("error", {}).get("field") == "file",
             (started, rec))
    s, got = vm_get(a, "escape")
    pt.check("and nothing was made of it", s == 404, (s, got))

    started, rec = vm_job(a, "create", {"name": "win1", "os": "vms", "url": url + "raw.img"})
    pt.check("a guest OS other than linux or windows is refused before a download", rec is not None
             and rec.get("status") == "invalid" and rec.get("result", {}).get("error", {}).get("field") == "os"
             and not any(n.get("text", "").startswith("download:") for n in rec.get("notes", [])), (started, rec))
    started, rec = vm_job(a, "create", {"name": "win1", "os": "windows", "url": url + "raw.img",
                                       "password": "not-cloud-init"})
    pt.check("Windows takes no cloud-init password", rec is not None and rec.get("status") == "invalid"
             and rec.get("result", {}).get("error", {}).get("field") == "password"
             and not any(n.get("text", "").startswith("download:") for n in rec.get("notes", [])), (started, rec))
    started, rec = vm_job(a, "create", {"name": "win1", "os": "windows", "url": url + "raw.img",
                                       "cpu_model": "host", "sha": False, "memory_mib": 64, "cpus": 1, "start": True})
    pt.check("a Windows image downloaded and started by the same API job", rec is not None
             and rec.get("status") == "ok" and isinstance(rec.get("result", {}).get("id"), int)
             and rec.get("result", {}).get("keys") == 0, (started, rec))
    s, _, configured = a.request("POST", "/v1/call/vm/config_get", {"name": "win1"})
    text = configured.get("text", "")
    pt.check("its vm.toml: CloudHv with Hyper-V, its disk alone, no seed",
             s == 200 and all(w in text for w in ('kernel = "/lib/CLOUDHV.fd"', "firmware = true", "hyperv = true",
                                                  'model = "host"', 'sha = false', 'disks = ["disk.raw"]'))
             and "seed.iso" not in text, (s, configured))
    s, got = vm_get(a, "win1")
    pt.check("and the API lists no cloud-init disk for it", s == 200
             and [d.get("file") for d in got.get("disks", [])] == ["disk.raw"], (s, got))
    started, rec = vm_job(a, "stop", {"name": "win1", "secs": 0})
    pt.check("the Windows VM stopped", rec is not None and rec.get("status") == "ok", (started, rec))
    started, rec = vm_job(a, "delete", {"name": "win1"})
    pt.check("and deleted", rec is not None and rec.get("status") == "ok", (started, rec))

    s, _, body = a.request("POST", "/v1/jobs/vm/create", {"name": "c3", "url": url + "slow.img", "memory_mib": 64,
                                                           "size_bytes": 8 << 20, "check_capacity": True})
    job = body.get("id") if s == 202 else None
    going = None
    end = time.time() + 60
    while job is not None and time.time() < end:
        _, _, going = a.request("GET", "/v1/jobs/%d" % job)
        if going.get("done", 0) > 0 or going.get("state") == "done":
            break
        time.sleep(0.2)
    pt.check("a create of an image served slowly is under way", going is not None and going.get("state") == "running"
             and going.get("done", 0) > 0, going)
    if job is not None:
        s, _, held = r.request("POST", "/v1/call/vm/capacity", dims)
        pt.check("capacity is held during an automatic download", s == 429 and held.get("error", {}).get("code") == "busy", (s, held))
        s, _, body = a.request("POST", "/v1/jobs/%d/cancel" % job)
        rec = None
        end = time.time() + 60
        while time.time() < end:
            _, _, rec = a.request("GET", "/v1/jobs/%d" % job)
            if rec.get("state") == "done":
                break
            time.sleep(0.5)
        pt.check("cancelled, it stops as the next of the image comes", rec is not None and rec.get("state") == "done"
                 and rec.get("status") == "cancelled", rec)
    s, _, free = r.request("POST", "/v1/call/vm/capacity", dims)
    pt.check("cancel releases automatic admission", s == 200, (s, free))
    s, got = vm_get(a, "c3")
    s2, _, listed = a.request("POST", "/v1/call/vm/list")
    pt.check("and leaves nothing behind: no c3, nor a folder being made",
             s == 404 and not any(v.get("name") == "c3" for v in listed.get("vms", [])), (s, got, listed))
    a.close()


def fw_checks(k, pin):
    """The fw provider through the API (x86-64): the host's firewalls, as
    the module's docstring says them."""
    a = client(k, "admin", pin)
    r = client(k, "reader", pin)
    s, _, d = a.request("GET", "/v1/providers/fw")
    pt.check("the fw provider is on the bus, its descriptor served", s == 200 and d.get("provider") == "fw", (s, d))
    s, _, listed = r.request("POST", "/v1/call/fw/list")
    names = [f.get("name") for f in listed.get("firewalls", [])] if s == 200 else []
    pt.check("a reader lists the host's firewalls: default among them, in denied, out allowed",
             "default" in names and any(f.get("name") == "default" and f.get("in") == "deny" and f.get("out") == "allow"
                                        for f in listed.get("firewalls", [])), (s, listed))
    s, _, body = r.request("POST", "/v1/call/fw/create", {"name": "t-fw"})
    pt.check("a reader may not make one: 403", s == 403, (s, body))

    s, _, body = a.request("POST", "/v1/call/fw/create", {"name": "t-fw", "in": "deny"})
    pt.check("an admin makes t-fw", s == 200 and body.get("name") == "t-fw" and body.get("in") == "deny", (s, body))
    s, _, body = a.request("POST", "/v1/call/fw/create", {"name": "t-fw"})
    pt.check("and not twice: a conflict", s == 409, (s, body))
    s, _, body = a.request("POST", "/v1/call/fw/add", {"name": "t-fw", "rule": "allow in tcp 22 from 10.0.100.0/24"})
    pt.check("a rule added: the first", s == 200 and body.get("n") == 1 and body.get("cut") == 0, (s, body))
    s, _, body = a.request("POST", "/v1/call/fw/add", {"name": "t-fw", "rule": "allow sideways"})
    pt.check("one hv would not take, refused by its field", s == 400 and body.get("error", {}).get("field") == "rule",
             (s, body))
    s, _, got = r.request("POST", "/v1/call/fw/get", {"name": "t-fw"})
    pt.check("t-fw read back: its rule as hv writes it, no VM on it", s == 200
             and [x.get("rule") for x in got.get("rules", [])] == ["allow in tcp 22 from 10.0.100.0/24"]
             and got.get("firewall", {}).get("vms") == [], (s, got))

    s, _, original = r.request("POST", "/v1/call/fw/inspect", {"name": "t-fw"})
    pt.check("reviewed file has a content version", s == 200 and len(original.get("file_sha256", "")) == 64, original)
    new = {"name": "t-fw", "in": "deny", "out": "allow", "file_sha256": original["file_sha256"],
           "rule_count": 1, "rules": ["allow in udp 53"]}
    for bad in [dict(new, rule_count=2), dict(new, rules=["invalid"]), dict(new, rules=None)]:
        s, _, result = a.request("POST", "/v1/call/fw/replace", bad)
        pt.check("invalid replacement is refused", s == 400, result)
    s, _, result = a.request("POST", "/v1/call/fw/replace", new)
    pt.check("replace exactly the reviewed file", s == 200 and result.get("written"), result)
    s, _, result = a.request("POST", "/v1/call/fw/replace", dict(new, rules=[], rule_count=0))
    pt.check("a stale file version cannot clear a policy", s == 409, result)
    s, _, saved = a.request("POST", "/v1/call/fw/inspect", {"name": "t-fw"})
    pt.check("no partial edit survived", saved.get("rules") == new["rules"] and saved["file_sha256"] != new["file_sha256"], saved)

    s, _, body = a.request("POST", "/v1/call/fw/assign", {"vm": "t1", "firewall": "t-fw"})
    pt.check("t1, with no NIC, put on no firewall: a conflict, saying why", s == 409
             and "no NIC" in body.get("error", {}).get("message", ""), (s, body))
    s, _, body = a.request("POST", "/v1/call/vm/config_set",
                           {"name": "t1", "text": 'kernel = "/lib/hvboot"\nmemory = 64\nnet = true\n'})
    pt.check("t1 given a NIC through its vm.toml", s == 200, (s, body))
    s, _, body = a.request("POST", "/v1/call/fw/assign", {"vm": "t1", "firewall": "t-fw"})
    pt.check("t1 put on it: its vm.toml says so", s == 200 and body.get("kept") is True, (s, body))
    s, got = vm_get(a, "t1")
    pt.check("t1's row says its firewall", s == 200 and got.get("vm", {}).get("firewall") == "t-fw", got)
    s, _, conf = a.request("POST", "/v1/call/vm/config_get", {"name": "t1"})
    pt.check("and its vm.toml", s == 200 and 'firewall = "t-fw"' in conf.get("text", ""), (s, conf))
    s, _, body = a.request("POST", "/v1/call/fw/assign", {"vm": "no-such-vm", "firewall": "t-fw"})
    pt.check("a VM there is not, refused by its field", s == 404 and body.get("error", {}).get("field") == "vm",
             (s, body))
    s, _, body = a.request("POST", "/v1/call/fw/delete", {"name": "t-fw"})
    pt.check("t-fw's delete refused while t1 names it", s == 409 and "t1" in body.get("error", {}).get("message", ""),
             (s, body))
    s, _, body = a.request("POST", "/v1/call/fw/assign", {"vm": "t1", "firewall": "default"})
    pt.check("t1 put back on default", s == 200, (s, body))
    s, _, body = a.request("POST", "/v1/call/fw/delete", {"name": "t-fw"})
    pt.check("and t-fw deleted", s == 200 and body.get("deleted") == "t-fw", (s, body))
    s, _, body = a.request("POST", "/v1/call/fw/delete", {"name": "default"})
    pt.check("default is never deleted", s == 409, (s, body))
    a.close()
    r.close()


def scrypt_hash(password):
    """A password hashed as nos-install hashes it."""
    import base64
    import hashlib
    salt = os.urandom(16)
    n, r, p = 1 << 15, 8, 1
    digest = hashlib.scrypt(password.encode(), salt=salt, n=n, r=r, p=p, maxmem=128 * n * r * 2, dklen=32)
    return "scrypt$%d$%d$%d$%s$%s" % (n, r, p, base64.b64encode(salt).decode(), base64.b64encode(digest).decode())


def panel_checks(k, pin, log):
    """The panel's VM, as /etc/rc's `api panel create` has it made: its job,
    and the VM, the client and the allowlist it leaves."""
    a = client(k, "admin", pin)
    found = None
    end = time.time() + 120
    while time.time() < end and not found:
        found = re.search(r"api: the panel's VM is being made: job (\d+)", open(log, errors="replace").read())
        time.sleep(1)
    if not pt.check("/etc/rc's api panel create has the vm provider make the panel's VM, as a job", found,
                    [line for line in open(log, errors="replace").read().splitlines() if "api" in line][-10:]):
        return
    job = int(found.group(1))
    rec = None
    end = time.time() + 300
    while time.time() < end:
        _, _, rec = a.request("GET", "/v1/jobs/%d" % job)
        if rec.get("state") == "done":
            break
        time.sleep(1)
    result = (rec or {}).get("result", {})
    pt.check("which makes it and starts it: the highest port of the switch its own", rec is not None
             and rec.get("status") == "ok" and result.get("port") == PANEL_PORT and isinstance(result.get("id"), int),
             rec)
    s, got = vm_get(a, "panel")
    vm = got.get("vm", got) if s == 200 else {}
    pt.check("the panel's VM: protected, its port's address, the memory it was told", vm.get("protected") is True
             and vm.get("port") == PANEL_PORT and vm.get("ip") == PANEL_IP and vm.get("memory_mib") == 64, (s, got))
    s, _, conf = a.request("POST", "/v1/call/vm/config_get", {"name": "panel"})
    text = conf.get("text", "") if s == 200 else ""
    pt.check("its vm.toml: nos's 39233 forwarded to its 443, its port, protected, booted again when it resets, "
             "judged by its firewall", 'forward = ["39233:443"]' in text and "port = %d" % PANEL_PORT in text
             and "protected = true" in text and "restart = true" in text and 'firewall = "panel"' in text, text)
    s, _, fw = a.request("POST", "/v1/call/fw/get", {"name": "panel"})
    pt.check("its firewall, panel: nothing comes in but at its 443; the VM running on it",
             s == 200 and [x.get("rule") for x in fw.get("rules", [])] == ["allow in tcp 443"]
             and fw.get("firewall", {}).get("in") == "deny" and fw.get("firewall", {}).get("vms") == ["panel"],
             (s, fw))
    s, _, body = a.request("POST", "/v1/call/api/clients")
    panel = [c for c in body.get("clients", []) if c.get("name") == "panel"] if s == 200 else []
    pt.check("its key is let in as panel, an admin", len(panel) == 1 and panel[0].get("role") == "admin", (s, body))
    s, _, status = a.request("POST", "/v1/call/api/status")
    allow = {e.get("nic"): e.get("networks") for e in status.get("allow", [])} if s == 200 else {}
    pt.check("and its address alone on hv0, from the next connection on", allow.get("hv0") == [PANEL_IP + "/32"],
             (s, allow))
    listeners = {e.get("nic"): e.get("state") for e in status.get("listeners", [])} if s == 200 else {}
    pt.check("the API listens on eth0 and hv0 at once",
             listeners.get("eth0") == "listening" and listeners.get("hv0") == "listening", (s, listeners))
    started, rec = vm_job(a, "delete", {"name": "panel"})
    pt.check("the panel's VM is not deleted without force", rec is not None and rec.get("status") == "conflict",
             (started, rec))
    # Its core given back for the vm checks: a guest's cores are its own,
    # and this machine has one to give
    started, rec = vm_job(a, "stop", {"name": "panel"})
    pt.check("nor stopped", rec is not None and rec.get("status") == "conflict", (started, rec))
    started, rec = vm_job(a, "stop", {"name": "panel", "force": True, "secs": 0})
    s, got = vm_get(a, "panel")
    pt.check("but with force", rec is not None and rec.get("status") == "ok" and s == 200
             and got.get("vm", {}).get("state") == "off", (started, rec, got))
    a.close()
    return panel[0]["key"] if panel else None


def read_root(tmp, image, path):
    """A file of nos's root, read off its image once nos is off: by
    debugfs, here or in the builder image."""
    cmd = "debugfs -R 'cat %s' %s 2>/dev/null"
    if shutil.which("debugfs"):
        out = subprocess.run(["sh", "-c", cmd % (path, image)], capture_output=True)
    else:
        out = subprocess.run(["docker", "run", "--platform", "linux/amd64", "--rm", "-v",
                              "%s:/img:ro" % os.path.dirname(image), "nos-builder", "sh", "-c",
                              cmd % (path, "/img/" + os.path.basename(image))], capture_output=True)
    return out.stdout.decode(errors="replace")


def literal_block(text, path):
    """The content of the file `path` of cloud-config's write_files: its
    literal block, unindented."""
    lines = text.splitlines()
    for i, line in enumerate(lines):
        if line.strip() == "- path: " + path:
            j = i + 1
            while j < len(lines) and not lines[j].strip().startswith("content: |"):
                j += 1
            out = []
            for line in lines[j + 1:]:
                if line and not line.startswith("      "):
                    break
                out.append(line[6:])
            return "\n".join(out).strip("\n") + "\n"
    return ""


def pem_pair_handshake(tmp, server_cert, server_key, client_cert, client_key):
    """Whether OpenSSL takes the panel's certificates and keys as they
    are -- each key its certificate's -- in a TLS 1.3 handshake, the server
    requiring the client's certificate."""
    import threading
    files = {}
    for name, text in (("sc", server_cert), ("sk", server_key), ("cc", client_cert), ("ck", client_key)):
        files[name] = os.path.join(tmp, "panel-" + name + ".pem")
        with open(files[name], "w") as f:
            f.write(text)
    try:
        sctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        sctx.minimum_version = ssl.TLSVersion.TLSv1_3
        sctx.load_cert_chain(files["sc"], files["sk"])
        sctx.verify_mode = ssl.CERT_REQUIRED
        sctx.load_verify_locations(files["cc"])
        cctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        cctx.check_hostname = False
        cctx.load_verify_locations(files["sc"])
        cctx.load_cert_chain(files["cc"], files["ck"])
    except (ssl.SSLError, OSError) as e:
        return "loading: %s" % e
    a, b = socket.socketpair()
    got = {}

    def serve():
        try:
            with sctx.wrap_socket(a, server_side=True) as s:
                got["client"] = s.getpeercert(binary_form=True)
                s.sendall(b"ok")
        except (ssl.SSLError, OSError) as e:
            got["error"] = str(e)

    t = threading.Thread(target=serve)
    t.start()
    try:
        with cctx.wrap_socket(b, server_hostname="nos-panel") as c:
            c.recv(2)
    except (ssl.SSLError, OSError) as e:
        got["error"] = str(e)
    t.join(10)
    return got.get("error") or (None if got.get("client") else "no client certificate")


def panel_files(tmp, image, pin, panel_key, password_hash, bundle_sha):
    """What `api panel create` left on nos's root, read once nos is off."""
    user = read_root(tmp, image, "/vms/panel/user-data")
    pt.check("the panel's user-data is cloud-config", user.startswith("#cloud-config\n"), user[:300])
    try:
        import yaml
        doc = yaml.safe_load(user)
        paths = [f.get("path") for f in doc.get("write_files", [])]
        pt.check("which YAML reads as written: the seed, the certificate, its key, the installer, run once",
                 paths == ["/etc/nos-panel/seed.json", "/etc/nos-panel/tls/cert.pem", "/etc/nos-panel/tls/key.pem",
                           "/usr/local/sbin/nos-panel-fetch"] and len(doc.get("runcmd", [])) == 1, doc)
    except ImportError:
        print("  (no PyYAML: the user-data read by lines alone)")
    try:
        seed = json.loads(literal_block(user, "/etc/nos-panel/seed.json"))
    except ValueError:
        seed = {}
    pt.check("its seed names the API on hv0 and its key, and the password's hash",
             seed.get("host_url") == "%s:%d" % (HV0_IP, PORT) and seed.get("host_pin") == pin
             and seed.get("password_hash") == password_hash, seed.keys())
    client_cert = seed.get("client_cert", "")
    der = ssl.PEM_cert_to_DER_cert(client_cert) if "BEGIN CERTIFICATE" in client_cert else b""
    pt.check("its client certificate's key is the one let in as panel", der and nc.fingerprint(der) == panel_key,
             panel_key)
    server_cert = literal_block(user, "/etc/nos-panel/tls/cert.pem")
    kept = read_root(tmp, image, "/etc/api/panel.pem")
    pt.check("its certificate as a server is the one the host keeps, for api panel to show",
             "BEGIN CERTIFICATE" in server_cert and server_cert.strip() == kept.strip(), kept[:200])
    why = pem_pair_handshake(tmp, server_cert, literal_block(user, "/etc/nos-panel/tls/key.pem"), client_cert,
                             seed.get("client_key", ""))
    pt.check("and OpenSSL takes both as they are, each key its certificate's, in a TLS 1.3 handshake", why is None,
             why)
    fetch = [line for line in user.splitlines() if line.startswith("  - [/usr/local/sbin/nos-panel-fetch")]
    pt.check("it fetches the bundle by its URL, held to its SHA-256",
             len(fetch) == 1 and "bundle.tar.gz" in fetch[0] and bundle_sha in fetch[0], fetch)
    toml = read_root(tmp, image, "/etc/api/api.toml")
    pt.check("api.toml lets the panel's address in on hv0, every line it had kept",
             'allow_hv0 = ["%s"]' % PANEL_IP in toml and toml.startswith("# api-test.py\nport = %d\n" % PORT)
             and "max_handshakes = 2" in toml, toml)


def placement_checks(tmp, k, pin):
    binary = os.environ.get("NOSCTL_BIN")
    if not binary:
        return
    config = os.path.join(tmp, "nosctl.toml")
    env = {k: v for k, v in os.environ.items() if not k.startswith("NOSCTL_")}

    def run(*args):
        return subprocess.check_output([binary, "--config", config, "--timeout", "60", *args],
                                       env=env, timeout=70, text=True)

    run("config", "create-context", "lab", "--cert", k["admin"][0], "--key", k["admin"][1])
    run("config", "add-host", "compute", "--endpoint", "https://127.0.0.1:%d" % PORT, "--pin", pin, "--seed")
    run("cluster", "init", "lab", "--node", "compute")
    run("config", "bind", "compute")
    run("db", "init", "control", "--via", "compute")
    first = json.loads(run("db", "create", "extra", "--nodes", "compute"))
    again = json.loads(run("db", "create", "extra", "--nodes", "compute"))
    pt.check("repeat database provisioning finds the original UUID",
             first["group_id"] == again["group_id"], (first, again))
    run("config", "bind-db", "compute")
    c = json.loads(run("db", "status", "control"))
    x = json.loads(run("db", "status", "extra"))
    pt.check("independent RDB instances have distinct UUIDs", c["group_id"] != x["group_id"], (c, x))
    run("db", "put", "control", "user/test", "control", "--expected", "0")
    run("db", "put", "extra", "user/test", "extra", "--expected", "0")
    rows = [json.loads(run("db", "get", name, "user/test"))["value"] for name in ("control", "extra")]
    pt.check("two independent databases keep the same key", rows == ["control", "extra"], rows)
    program = os.path.join(tmp, "reserve.json")
    with open(program, "w") as f:
        json.dump(dict(compare=[dict(op="modified", key="user/owner", revision=0)],
                       success=[dict(op="put", key="user/owner", value="compute"),
                                dict(op="counter", key="user/slots", value=5)], failure=[]), f)
    commits = [json.loads(run("db", "txn", "control", "-f", program)) for _ in range(2)]
    pt.check("one CAS wins and the retry changes no keys",
             [r["changed"] for r in commits] == [2, 0] and commits[0]["revision"] == commits[1]["revision"], commits)

    events = json.loads(run("db", "watch", "control", "--after", str(c["revision"]), "--once",
                            "--group-id", c["group_id"]))
    pt.check("watch reports two changed commits and keeps the two-key transaction intact",
             [len(b["changes"]) for b in events["batches"]] == [1, 2] and
             events["revision"] == commits[0]["revision"] and not events["more"], events)
    pt.check("the local RDB fits a complete snapshot",
             int(c["snapshot_required"]) <= int(c["snapshot_limit"]) and not c["snapshots_given_up"], c)
    for delta, expected in [(2**63 - 1, 2**63 + 4), (-(2**63), 4)]:
        with open(program, "w") as f:
            json.dump(dict(compare=[], success=[dict(op="add", key="user/slots", delta=str(delta),
                       min=0, max=str(2**64 - 1))], failure=[]), f)
        run("db", "txn", "control", "-f", program)
        row = json.loads(run("db", "get", "control", "user/slots"))
        pt.check("counter accepts a signed decimal delta %d" % delta, int(row["as_u64"]) == expected, row)

    initial = json.loads(run("controller", "status", "--node", "compute"))
    settings = os.path.join(tmp, "desired-node.toml")
    current = json.loads(run("node", "config", "get", "compute", "-o", "json"))["log_level"]
    with open(settings, "w") as f:
        f.write('apiVersion = "nos/v1alpha1"\nkind = "NodeSettings"\n[metadata]\nname = "compute"\n'
                '[spec]\nlog_level = %d # workstation-only comment\n' % ((current + 1) % 6))
    register = ["reconcile", "register", "-f", settings]
    saved = json.loads(run(*register))
    rid = saved["id"]
    seen = json.loads(run("controller", "run", "--reconcile", "--once"))
    pt.check("observation records drift without changing the node",
             seen["drifted"] == 1 and not seen["repaired"] and
             "workstation-only" not in run("reconcile", "get", rid), seen)
    enforced = json.loads(run(*register, "--enforce", "--expected", str(saved["revision"])))
    pt.check("repeated desired state needs no write", not json.loads(run(*register, "--enforce"))["change"])
    os.unlink(settings)
    fixed = json.loads(run("controller", "run", "--reconcile", "--once"))
    clean = json.loads(run("controller", "run", "--reconcile", "--once"))
    pt.check("a controller without the source file repairs once and then observes a match",
             fixed["repaired"] == 1 and clean["resources_checked"] == 1 and not clean["drifted"]
             and not json.loads(run("reconcile", "status", rid))["drift"], (fixed, clean))
    run("reconcile", "forget", rid, "--expected", str(enforced["revision"]), "--confirm", rid)
    pt.check("forget leaves live settings in place", not json.loads(run("reconcile", "list"))["items"] and
             json.loads(run("node", "config", "get", "compute", "-o", "json"))["log_level"] != current)
    with open(settings, "w") as f:
        f.write("log_level = %d\n" % current)
    run("node", "config", "apply", "compute", "-f", settings)
    fit = json.loads(run("controller", "schedule", "--cpus", "1", "--memory", "64MiB", "--node", "compute"))
    pt.check("native scheduler available before enabling power reconciliation",
             not initial["enabled"] and fit["candidates"][0]["host"] == "compute", (initial, fit))

    # More than one restore batch, including a binary counter and empty strings.
    with open(program, "w") as f:
        json.dump(dict(compare=[], success=[dict(op="put", key="user/empty%02d" % i, value="")
                                            for i in range(63)], failure=[]), f)
    run("db", "txn", "control", "-f", program)
    snapshot = os.path.join(tmp, "user.snapshot")
    summary = json.loads(run("db", "snapshot", "control", "--out", snapshot))
    dest = json.loads(run("db", "create", "restored", "--nodes", "compute"))
    again = json.loads(run("db", "create", "restored", "--nodes", "compute"))
    aliases = json.loads(run("db", "catalog"))["databases"]
    pt.check("catalog pins the new instance before repeated provisioning", len(aliases) == 1 and
             aliases[0]["group_id"] == dest["group_id"] == again["group_id"] != c["group_id"], aliases)
    action = ["db", "restore", "restored", "-f", snapshot, "--confirm", "restored"]
    verified = [json.loads(run(*action)) for _ in range(2)]
    restored = json.loads(run("db", "get", "restored", "user/slots"))
    pt.check("snapshot transfers only application records with a fresh UUID", int(restored["as_u64"]) == 4
             and summary["rows"] == 66 and all(v["verified"] for v in verified)
             and not os.stat(snapshot).st_mode & 0o077, (verified, restored))

    lease = json.loads(run("db", "lease", "grant", "extra", "worker", "--owner", "test", "--ttl", "30"))
    renewed = json.loads(run("db", "lease", "renew", "extra", "worker", "--owner", "test",
                             "--expected", str(lease["revision"]), "--ttl", "3"))
    pt.check("a renewal keeps the epoch and changes the revision",
             renewed["epoch"] == lease["epoch"] and renewed["revision"] > lease["revision"], renewed)
    with open(program, "w") as f:
        json.dump(dict(compare=[dict(op="lease", lease="worker", epoch=lease["epoch"])],
                       success=[dict(op="put", key="user/protected", value="claimed")], failure=[]), f)
    approved = json.loads(run("db", "txn", "extra", "-f", program))
    for _ in range(24):
        expired = json.loads(run("db", "watch", "extra", "--prefix", "leases/", "--once",
                                 "--after", str(renewed["revision"])))
        if expired["batches"]:
            break
        time.sleep(0.25)
    late = json.loads(run("db", "txn", "extra", "-f", program))
    pt.check("the leader expires a lease and a stale writer loses its predicate",
             approved["matched"] and not late["matched"] and expired["batches"] and
             expired["batches"][-1]["changes"] == [dict(key="leases/worker", deleted=True)], (expired, late))

    import hashlib
    run("db", "shard", "create", "cells", "--shards", "control@compute,extra@compute")
    keys = [next("acct%d" % k for k in range(64)
                 if hashlib.sha256(("acct%d" % k).encode()).digest()[7] % 2 == i) for i in range(2)]

    def transact(token, ops):
        with open(program, "w") as f:
            json.dump(ops, f)
        return json.loads(run("db", "shard", "txn", "cells", "--id", token, "-f", program))

    setup = [dict(op="put", key=k, value="100", expected=0) for k in keys]
    first = transact("init", setup)
    replayed = transact("init", setup)
    move = [dict(op="add", key=k, delta=d, min=0, max=200) for k, d in zip(keys, (-35, 35))]
    done = transact("transfer", move)
    move[1]["max"] = 140
    refused = transact("insufficient", move)
    got = json.loads(run("db", "shard", "get", "cells", *keys))["entries"]
    pt.check("two groups commit together, replay once and roll back a failed second prepare",
             first["committed"] and replayed["replayed"] and done["committed"] and not refused["committed"] and
             {r["shard"]: r["value"] for r in got} == {"control": "65", "extra": "135"}, got)

    # Optional end-to-end timing includes process startup, the TLS
    # connections, confirmed reads and all seven durable writes.
    rounds = int(os.environ.get("NOSCTL_SHARD_ROUNDS", "0"))
    if rounds:
        if not 1 <= rounds <= 10000:
            raise ValueError("NOSCTL_SHARD_ROUNDS must be 0..10000")
        samples = []
        balances = [65, 135]
        for i in range(rounds):
            delta = -1 if i % 2 == 0 else 1
            ops = [dict(op="add", key=k, delta=d, min=0, max=200) for k, d in zip(keys, [delta, -delta])]
            start = time.monotonic()
            result = transact("load-%d" % i, ops)
            samples.append(time.monotonic() - start)
            if not result["committed"] or result["replayed"]:
                raise RuntimeError("load transfer failed: %s" % result)
            balances[0] += delta
            balances[1] -= delta
        last = transact("load-%d" % (rounds - 1), ops)
        rows = json.loads(run("db", "shard", "scan", "cells"))["entries"]
        pt.check("shard load conserves the sum and replays the last transfer once",
                 last["committed"] and last["replayed"] and
                 {r["key"]: int(r["value"]) for r in rows} == dict(zip(keys, balances)), rows)
        samples.sort()
        def percentile(p):
            return samples[(rounds * p - 1) // 100] * 1000
        print("RDB shard load: %d transfers in %.2fs, %.2f/s, p50 %.2fms p95 %.2fms p99 %.2fms" %
              (rounds, sum(samples), rounds / sum(samples), percentile(50), percentile(95), percentile(99)))

    command = ["vm", "create", "allocated", "--file", "/images/raw.img", "--memory", "64MiB", "--cpus", "1"]
    preview = json.loads(run(*command, "--dry-run"))
    pt.check("IPC placement dry-run chose the verified member", preview.get("node") == "compute"
             and preview.get("computeTransport") == "ipc"
             and preview["computeProbes"] == preview["detailedChecks"] == 1, preview)
    models = json.loads(run("vm", "cpu-models", "--node", "compute"))
    pt.check("nosctl lists the node's available host profile",
             any(row["name"] == "host" and row["available"] for row in models["models"]), models)
    command += ["--cpu-model", "host", "--no-sha"]
    preview = json.loads(run(*command, "--dry-run"))
    pt.check("CPU filters use direct compute admission", preview.get("node") == "compute"
             and preview.get("computeTransport") != "ipc", preview)
    created = json.loads(run(*command))
    rows = json.loads(run("vm", "list", "-o", "json"))
    pt.check("automatic create on the real registry reports the same owner and UUID as inventory",
             created.get("status") == "ok" and created.get("node") == "compute" and
             [(r["owner"], r["uuid"]) for r in rows["items"] if r["name"] == "allocated"] ==
             [("compute", created["result"]["uuid"])], (created, rows))
    adoption = ["vm", "manage", "allocated", "--node", "compute", "--restart", "here"]
    preview = json.loads(run(*adoption, "--dry-run"))
    placement = json.loads(run(*adoption))
    replay = json.loads(run(*adoption))
    decision = json.loads(run("vm", "desired", "allocated"))
    account = json.loads(run("db", "get", "control", "capacity/compute"))
    pt.check("explicit adoption reserves the VM once and preserves its UUID",
             preview["uuid"] == placement["placement"]["uuid"] == created["result"]["uuid"] and
             placement == replay and decision["decision"]["value"] == "stopped" and
             account["reserved_cpus"] == preview["cpus"] and account["reserved_mib"] == 64, (account, decision))
    manifest = os.path.join(tmp, "power.toml")
    with open(manifest, "w") as f:
        f.write('apiVersion = "nos/v1alpha1"\nkind = "ManagedVM"\n[metadata]\nname = "allocated"\n'
                'uuid = "' + preview["uuid"] + '"\n[spec]\npower = "stopped"\n')
    applied = json.loads(run("apply", "-f", manifest, "--wait"))
    pt.check("unchanged managed manifest verifies the sealed owner without a new revision",
             applied["ready"] and not applied["applied"] and applied["observed"] == "off" and
             applied["revision"] == placement["revision"], applied)
    start = json.loads(run("vm", "start", "allocated"))
    wanted = json.loads(run("vm", "desired", "allocated"))["decision"]
    # The boot disk contains no OS. The VM can already have halted by the
    # time power is observed. Its start must consume exactly one permit.
    power = subprocess.run([binary, "--config", config, "--timeout", "60", "controller", "run", "--once"],
                           env=env, text=True, capture_output=True, timeout=70)
    attempt = json.loads(run("db", "get", "control", "attempts/allocated"))
    run("vm", "desired", "allocated", "running")
    same = json.loads(run("vm", "desired", "allocated"))["decision"]
    pt.check("repeating desired power cannot renew an attempt budget",
             same == wanted and json.loads(run("db", "get", "control", "attempts/allocated")) == attempt, same)
    pt.check("managed power consumes a guarded permit",
             attempt["value"] == "1" and attempt["modified"] > wanted["modified"] and
             (power.returncode == 0 or "desired state remains unconfirmed" in power.stderr),
             (attempt, power.stdout, power.stderr))

    run("vm", "stop", "allocated")
    stopped = json.loads(run("vm", "desired", "allocated"))["decision"]
    pt.check("manual power changes advance durable desired state before execution",
             start.get("committed") and wanted["value"] == "running" and stopped["value"] == "stopped" and
             stopped["modified"] > wanted["modified"] > placement["revision"], (start, wanted, stopped))
    run("controller", "run", "--once")
    run("vm", "unmanage", "allocated", "--confirm", "allocated")
    replay = json.loads(run("vm", "unmanage", "allocated", "--confirm", "allocated"))
    pt.check("a lost release reply is retried only for the last owner", replay.get("replay") and
             replay["host"] == "compute", replay)
    pt.check("releasing an idle VM restores its capacity without deleting the folder",
             not json.loads(run("db", "scan", "control", "--prefix", "capacity/"))["entries"] and
             not json.loads(run("vm", "managed"))["items"])
    run("vm", "delete", "allocated", "--node", "compute", "--confirm", "allocated")
    deferred = json.loads(run(*command, "--no-wait"))
    held = json.loads(run("db", "scan", "control", "--prefix", "reservations/"))
    pt.check("unobserved VM creation keeps both claims",
             sorted(r["key"] for r in held["entries"]) == ["reservations/node/compute", "reservations/vm/allocated"], held)
    other = os.path.join(tmp, "second.toml")
    shutil.copyfile(config, other)
    os.chmod(other, 0o600)
    resumed = json.loads(subprocess.check_output([binary, "--config", other, "--timeout", "60", "operation",
                            "resume", str(deferred["operation"])], env=env, text=True, timeout=70))
    pt.check("second workstation observes the original job", resumed["status"] == "ok" and
             str(resumed["id"]) == str(deferred["id"]), resumed)
    run("vm", "delete", "allocated", "--node", "compute", "--confirm", "allocated")
    unattended = json.loads(run(*command, "--no-wait"))
    run("controller", "enable", "--node", "compute")
    try:
        for _ in range(40):
            leases = json.loads(run("db", "scan", "control", "--prefix", "leases/"))["entries"]
            if leases:
                break
            time.sleep(0.25)
        pt.check("native power worker holds the lease", [e["key"] for e in leases] == ["leases/nosctl-controller"], leases)
        for _ in range(10):
            report = json.loads(run("controller", "run", "--operations-only", "--once"))
            if report["completed"]:
                break
            time.sleep(0.3)
        after = json.loads(run("db", "scan", "control", "--prefix", "leases/"))["entries"]
        pt.check("journal recovery preserves native power authority", len(after) == len(leases) == 1 and
                 after[0]["key"] == leases[0]["key"] and after[0]["created"] == leases[0]["created"]
                 and report["placements_checked"] == 0, after)
    finally:
        run("controller", "disable", "--node", "compute")
    for _ in range(40):
        if not json.loads(run("db", "scan", "control", "--prefix", "leases/"))["entries"]:
            break
        time.sleep(0.25)
    receipt = json.loads(run("operation", "get", str(unattended["operation"])))
    pt.check("a controller finishes the original accepted job and relinquishes its lease",
             report["completed"] == 1 and receipt["outcome"] == "ok" and receipt["complete"] and
             receipt["job-run"] == unattended["id"] and
             not json.loads(run("db", "scan", "control", "--prefix", "leases/"))["entries"], (report, receipt))
    run("vm", "delete", "allocated", "--node", "compute", "--confirm", "allocated")
    worker = subprocess.Popen([binary, "--config", other, "controller", "run"], env=env)
    try:
        for _ in range(25):
            leases = json.loads(run("db", "scan", "control", "--prefix", "leases/"))["entries"]
            if leases:
                break
            time.sleep(0.25)
        pt.check("the background worker claims the controller lease",
                 [e["key"] for e in leases] == ["leases/nosctl-controller"], leases)
        second = subprocess.run([binary, "--config", config, "controller", "run", "--once"],
                                env=env, timeout=40, capture_output=True, text=True)
        pt.check("a second worker cannot acquire an outstanding claim",
                 second.returncode != 0 and "lease already held" in second.stderr, second.stderr)
        watched = json.loads(run(*command, "--no-wait"))
        for _ in range(30):
            receipt = json.loads(run("operation", "get", str(watched["operation"])))
            if receipt.get("complete"):
                break
            time.sleep(0.45)
        pt.check("a running controller sees a new job after its scan and records exactly its handle",
                 worker.poll() is None and receipt.get("complete") and receipt.get("outcome") == "ok" and
                 receipt.get("job-run") == watched["id"], receipt)
    finally:
        worker.terminate()
        worker.wait(timeout=10)
    run("vm", "delete", "allocated", "--node", "compute", "--confirm", "allocated")
    run("vnet", "init", "fabric", "--via", "compute")
    manifest = os.path.join(tmp, "app.toml")
    with open(manifest, "w") as f:
        f.write('apiVersion = "nos/v1alpha1"\nkind = "VNet"\n[metadata]\nname = "app"\n'
                '[spec]\nsubnet = "10.20.0.0/24"\nmtu = 1400\nencrypt = true\n')
    diff = json.loads(run("apply", "-f", manifest, "--dry-run"))
    net = json.loads(run("apply", "-f", manifest, "--wait"))
    again = json.loads(run("diff", "-f", manifest, "--exit-code"))
    pt.check("VNet apply reaches the keeper, then diff is empty", diff["action"] == "create" and
             net["ready"] and again["action"] == "unchanged", (diff, net, again))
    policy = json.loads(run("status", "vnetfirewall", "default"))["firewall"]
    with open(manifest, "w") as f:
        f.write('apiVersion = "nos/v1alpha1"\nkind = "VNetFirewall"\n[metadata]\nname = "default"\n'
                'group_id = "{group_id}"\nid = {id}\nrevision = {revision}\n'.format(**policy) +
                '[spec]\ninbound = "deny"\noutbound = "allow"\nrules = ["deny in tcp 22", "allow in tcp 22,443"]\n')
    diff = json.loads(run("apply", "-f", manifest, "--dry-run"))
    changed = json.loads(run("apply", "-f", manifest, "--wait"))
    again = json.loads(run("diff", "-f", manifest, "--exit-code"))
    pt.check("firewall policy committed once in order and installed",
             changed["ready"] and diff["change"] and not again["change"] and
             changed["firewall"]["revision"] == policy["revision"] + 1 and
             changed["firewall"]["rules"] == diff["desired"]["rules"], changed)
    for reason, data in [("stale revision", diff["desired"]),
                         ("omitted list", dict(changed["firewall"], rule_count=0)),
                         ("partial list", dict(changed["firewall"], rules=["allow in tcp 443"], rule_count=2))]:
        if reason == "omitted list":
            del data["rules"]
        failed = subprocess.run([binary, "--config", config, "call", "vnet", "firewall_apply",
                                 json.dumps(data), "--node", "compute"], env=env, timeout=60, capture_output=True, text=True)
        pt.check("reject " + reason, failed.returncode != 0, failed.stderr)
    stable = json.loads(run("wait", "vnetfirewall", "default", "--for", "ready"))
    pt.check("refused changes leave the installed firewall intact", stable["firewall"] == changed["firewall"], stable)
    def vnet(action, **params):
        return json.loads(run("call", "vnet", action, json.dumps(params), "--node", "compute"))

    address = "198.51.100.55"
    vnet("firewall_create", name="tenant")
    tenant = json.loads(run("status", "vnetfirewall", "tenant"))["firewall"]
    vnet("public_add", address=address, host="compute")
    port = vnet("attach", network="app", uuid="f7000000-0000-4000-8000-0123456789ab")["port"]
    binding = json.loads(run("status", "vnetport", str(port)))["binding"]
    header = ('apiVersion = "nos/v1alpha1"\nkind = "VNetPort"\n[metadata]\nname = "{port}"\n'
              'group_id = "{group_id}"\nuuid = "{uuid}"\ngeneration = {generation}\n'
              'revision = {revision}\n[spec]\n').format(**binding)
    with open(manifest, "w") as f:
        f.write(header + 'firewall_id = %s\npublic_ip = "%s"\ngateway = %s\n' %
                (tenant["id"], address, binding["node"]))
    preview = json.loads(run("apply", "-f", manifest, "--dry-run"))
    accepted = json.loads(run("apply", "-f", manifest))["binding"]
    again = json.loads(run("diff", "-f", manifest, "--exit-code"))
    pt.check("one VNet revision sets the port policy and free address",
             preview["change"] and not again["change"] and accepted["revision"] == binding["revision"] + 1 and
             accepted["public_ip"] == address and accepted["gateway"] == binding["node"] and
             accepted["firewall_id"] == tenant["id"], accepted)
    with open(manifest, "w") as f:
        f.write(header + "firewall_id = %s\n" % binding["firewall_id"])
    stale = subprocess.run([binary, "--config", config, "apply", "-f", manifest],
                           env=env, timeout=60, capture_output=True, text=True)
    still = json.loads(run("status", "vnetport", str(port)))["binding"]
    pt.check("a stale table revision cannot reassign the port", stale.returncode != 0 and
             "port table changed" in stale.stderr and still == accepted, (stale.stderr, still))
    network_dir = os.path.join(tmp, "network-rules")
    os.mkdir(network_dir)
    with open(os.path.join(network_dir, "policy.toml"), "w") as f:
        f.write('apiVersion = "nos/v1alpha1"\nkind = "VNetFirewall"\n[metadata]\nname = "default"\n'
                'group_id = "{group_id}"\nid = {id}\nrevision = {revision}\n'.format(**stable["firewall"]) +
                '[spec]\ninbound = "deny"\noutbound = "allow"\nrules = []\n')
    with open(os.path.join(network_dir, "binding.toml"), "w") as f:
        f.write(header.replace('revision = %s' % binding["revision"], 'revision = %s' % accepted["revision"]) +
                'firewall_id = %s\n' % binding["firewall_id"])
    plans = json.loads(run("apply", "-f", network_dir, "--dry-run"))
    pt.check("the bundle orders the policy before its port",
             [x["file"] for x in plans["items"]] == ["policy.toml", "binding.toml"], plans)
    published = json.loads(run("apply", "-f", network_dir))
    current = json.loads(run("status", "vnetport", str(port)))["binding"]
    pt.check("the port follows only the verified policy revision and preserves its address",
             published["complete"] and current["firewall_id"] == binding["firewall_id"] and
             current["public_ip"] == address and current["revision"] == accepted["revision"] + 2, current)
    pt.check("a second network bundle diff is empty",
             not json.loads(run("diff", "-f", network_dir, "--exit-code"))["change"])
    vnet("port_delete", port=port)
    vnet("public_remove", address=address)
    run("call", "fw", "create", '{"name":"host-edge"}', "--node", "compute")
    local = json.loads(run("status", "hostfirewall", "host-edge", "--node", "compute"))
    with open(manifest, "w") as f:
        f.write('apiVersion = "nos/v1alpha1"\nkind = "HostFirewall"\n[metadata]\nname = "host-edge"\n'
                'host = "compute"\nhost_id = "{host_id}"\nfile_sha256 = "{file_sha256}"\n'.format(**local) +
                '[spec]\ninbound = "deny"\noutbound = "allow"\nrules = ["allow in tcp 443"]\n')
    preview = json.loads(run("diff", "-f", manifest))
    applied = json.loads(run("apply", "-f", manifest, "--wait"))
    same = json.loads(run("apply", "-f", manifest))
    pt.check("local firewall update is idempotent on a pinned host", preview["change"] and applied["ready"] and
             applied["effect"]["written"] and same["file_sha256"] == applied["file_sha256"] and
             same["rules"] == ["allow in tcp 443"] and "effect" not in same, (applied, same))
    uid = "15000000-0000-4000-8000-0123456789ab"
    text = '# preserve this comment\nkernel = "/lib/pulse"\nmemory = 96\nnet = true\nuuid = "' + uid + '"\n'
    run("call", "vm", "config_set", json.dumps(dict(name="t1", text=text)), "--node", "compute")
    def forward(port, dest=443):
        with open(manifest, "w") as f:
            f.write('apiVersion = "nos/v1alpha1"\nkind = "TCPForward"\n[metadata]\nname = "t1"\n'
                    'host = "compute"\nhost_id = "' + local["host_id"] + '"\nuuid = "' + uid + '"\n'
                    '[spec]\nport = %d\nguest_port = %d\n' % (port, dest))
    def refused(reason):
        failed = subprocess.run([binary, "--config", config, "apply", "-f", manifest],
                                env=env, timeout=60, capture_output=True, text=True)
        if failed.returncode == 0 or reason not in failed.stderr:
            print("unexpected apply outcome", failed.returncode, failed.stdout, failed.stderr)
            return False
        return True
    def settings(size):
        old = json.loads(run("status", "vmsettings", "t1", "--node", "compute"))
        with open(manifest, "w") as f:
            f.write('apiVersion = "nos/v1alpha1"\nkind = "VMSettings"\n[metadata]\nname = "t1"\n'
                    'host = "compute"\nhost_id = "{host_id}"\nuuid = "{uuid}"\n'
                    'config_sha256 = "{config_sha256}"\n'.format(**old) +
                    '[spec]\ncpus = 1\nmemory_mib = %d\n' % size)
        return old

    saved = settings(128)
    preview = json.loads(run("apply", "-f", manifest, "--dry-run"))
    updated = json.loads(run("apply", "-f", manifest, "--wait"))
    again = json.loads(run("diff", "-f", manifest, "--exit-code"))
    pt.check("only saved RAM changes, at the exact reviewed version",
             saved["memory_mib"] == 96 and preview["action"] == "update" and updated["ready"] and
             updated["memory_mib"] == 128 and updated["config_sha256"] == preview["current"]["proposed_sha256"] and
             not again["change"], updated)
    editor = client(k, "admin", pin)
    s, _, file = editor.request("POST", "/v1/call/vm/config_get", {"name": "t1"})
    pt.check("config_get returns the saved file version and preserves comments and previous file",
             s == 200 and file["prev"] and file["config_sha256"] == updated["config_sha256"] and
             file["text"] == text.replace("memory = 96", "memory = 128"), file)
    s, _, error = editor.request("POST", "/v1/call/vm/config_set",
                                 dict(name="t1", text=text, config_sha256=saved["config_sha256"]))
    pt.check("a stale editor cannot replace vm.toml", s == 409, error)
    for reason, body in [("stale config", dict(name="t1", uuid=uid, cpus=2, config_sha256=saved["config_sha256"])),
                         ("wrong UUID", dict(name="t1", uuid=uid.replace("15", "16", 1), cpus=2,
                                             config_sha256=updated["config_sha256"]))]:
        s, _, error = editor.request("POST", "/v1/call/vmctl/settings_apply", body)
        pt.check("typed edit refuses " + reason, s == 409, error)
    editor.close()
    still = json.loads(run("wait", "vmsettings", "t1", "--node", "compute", "--for", "ready"))
    pt.check("refusals leave the saved configuration intact", still["config_sha256"] == updated["config_sha256"], still)
    forward(39233)
    pt.check("a saved panel port cannot be claimed even while stopped", refused("already saved by panel"))
    forward(39229)
    deferred = json.loads(run("apply", "-f", manifest))
    pt.check("stopped guest records a deferred forward", deferred["deferred"] and not deferred["ready"] and
             deferred["saved"] == 443 and deferred["listener"] is None, deferred)
    run("vm", "start", "t1", "--node", "compute")
    def listener(port):
        return json.loads(run("wait", "tcpforward", "t1", "--node", "compute", "--port", str(port), "--for", "ready"))
    # First start can persist the switch port assigned to t1.
    started = listener(39229)
    pt.check("first start publishes the saved listener", started["listener"] == 443)
    live_settings = settings(192)
    preview = json.loads(run("diff", "-f", manifest))
    pt.check("a running VM needs an explicit stop before editing",
             preview["action"] == "RestartRequired" and preview["blocked"] and refused("stopped VM"), preview)
    editor = client(k, "admin", pin)
    s, _, error = editor.request("POST", "/v1/call/vmctl/settings_apply",
                                 dict(name="t1", uuid=uid, memory_mib=192, config_sha256=live_settings["config_sha256"]))
    pt.check("the owner also refuses a live edit", s == 409, error)
    editor.close()
    forward(PORT)
    refused_busy = refused("would not listen")
    unchanged = listener(39229)
    pt.check("a busy TCP port cannot change the saved config", refused_busy and
             unchanged["config_sha256"] == started["config_sha256"], (started, unchanged))
    forward(39230, 80)
    live = json.loads(run("apply", "-f", manifest, "--wait"))
    again = json.loads(run("apply", "-f", manifest))
    pt.check("one live forward, idempotent on reapply", live["ready"] and live == again and live["listener"] == 80, live)
    forward(39230, 8080)
    pt.check("a conflicting target cannot replace the listener", refused("another destination") and listener(39230)["listener"] == 80)
    run("vm", "stop", "t1", '{"secs":0}', "--node", "compute")
    after = json.loads(run("status", "tcpforward", "t1", "--node", "compute", "--port", "39230"))
    pt.check("guest stop removes the listener but keeps its destination", after["deferred"] and after["saved"] == 80, after)
    run("vm", "start", "t1", "--node", "compute")
    pt.check("both forwards restored once after restart", listener(39229)["ready"] and listener(39230)["ready"])
    run("vm", "stop", "t1", '{"secs":0}', "--node", "compute")
    run("nbs", "init", "storage", "--via", "compute")
    images = json.loads(run("image", "list", "-o", "json"))
    pt.check("confirmed image inventory on a new NBS group", images["images"] == [], images)
    local = json.loads(run("image", "local"))
    records = json.loads(run("operation", "list"))["operations"]
    reservations = json.loads(run("db", "scan", "control", "--prefix", "reservations/"))
    pt.check("finished VM jobs release reservations", reservations["entries"] == [], reservations)
    desired = json.loads(run("db", "scan", "control", "--prefix", "resources/vnet/"))
    pt.check("VNet intent persisted under its group ID", len(desired["entries"]) == 1 and
             desired["entries"][0]["key"].endswith("/app"), desired)

    pt.check("VNet apply checkpointed to RDB", any(r["kind"] == "apply" and r["complete"] for r in records), records)
    pt.check("settings apply checkpointed exactly once",
             sum(r["kind"] == "vm_settings" and r["complete"] for r in records) == 1, records)
    pt.check("port apply checkpointed to RDB", any(r["kind"] == "port_apply" and r["complete"] for r in records), records)
    pt.check("firewall apply checkpointed to RDB", any(r["kind"] == "firewall_apply" and r["complete"] for r in records), records)
    other = os.path.join(tmp, "other.toml")
    shutil.copyfile(config, other)
    os.chmod(other, 0o600)
    found = json.loads(subprocess.check_output([binary, "--config", other, "operation", "get",
                                                str(records[0]["id"])], env=env, timeout=60, text=True))
    pt.check("a second client without a local journal reads the committed checkpoint", found["complete"], found)
    pt.check("local image source listed separately", "raw.img" in json.dumps(local), local)

    # Simulate both sides of the gap between the sent marker and job ID.
    # No normal client persists the job body or has to resubmit it.
    def prepare(number, name):
        plan = dict(kind="job", provider="vm", method="create", host="compute",
                    resource=name, dispatch="receipt-v1")
        record = {"id": number, "cluster": receipt["cluster"], "plan": plan, "sent-run": receipt["sent-run"]}
        rev = json.loads(run("call", "rdb", "checkpoint", json.dumps(dict(group_id=c["group_id"], name="control",
                         operation=number, expected=0, value=json.dumps(record))), "--node", "compute"))
        return ["call", "vmctl", "submit", json.dumps(dict(name=name, file="/images/raw.img", memory_mib=64,
                control_group=c["group_id"], operation_id=number, claim_rev=rev["revision"],
                owner_boot=record["sent-run"]["boot"])), "--node", "compute"]

    stale = {"id": 77000, "cluster": receipt["cluster"], "plan": dict(kind="job", provider="vm",
             method="create", host="compute", resource="stale", dispatch="receipt-v1"), "sent-run": receipt["sent-run"]}
    body = dict(group_id=c["group_id"], name="control", operation=77000, expected=0, value=json.dumps(stale), observer_epoch=1)
    result = subprocess.run([binary, "--config", config, "call", "rdb", "checkpoint", json.dumps(body),
                             "--node", "compute"], env=env, timeout=60, capture_output=True, text=True)
    pt.check("expired observer cannot create an operation", result.returncode != 0 and
             not json.loads(run("db", "scan", "control", "--prefix", "operations/77000"))["entries"], result.stderr)
    unsent = prepare(77001, "unsent")
    closed = json.loads(run("operation", "resume", "77001"))
    late = subprocess.run([binary, "--config", config, *unsent], env=env, timeout=60, capture_output=True, text=True)
    pt.check("resume closes an absent submission before a delayed POST",
             closed["status"] == "not_submitted" and late.returncode != 0 and "closed" in late.stderr, late.stderr)
    lost = prepare(77002, "lost")
    original = json.loads(run(*lost))
    duplicate = json.loads(run(*lost))
    pt.check("the owner deduplicates a create even when no job ID reached RDB",
             original["id"] == duplicate["id"] != 0, (original, duplicate))
    owner = receipt["sent-run"]
    handle = "compute/%s/%s/%s" % (owner["id"], owner["boot"], original["id"])
    for _ in range(50):
        job = json.loads(run("job", "get", handle))
        if job["state"] == "done":
            break
        time.sleep(0.2)
    pt.check("the uncheckpointed job finished before reboot", job.get("status") == "ok", job)

    # Fill the bounded job history with unrelated work on this boot. The
    # create slot survives eviction independently of the old job table.
    peer = client(k, "admin", pin)
    try:
        for _ in range(32):
            status, _, nap = peer.request("POST", "/v1/jobs/modtest/nap")
            if status != 202:
                raise RuntimeError("could not advance job history: %s" % nap)
            for _ in range(100):
                time.sleep(0.02)
                _, _, rec = peer.request("GET", "/v1/jobs/%s" % nap["id"])
                if rec.get("state") == "done":
                    break
        status, _, _ = peer.request("GET", "/v1/jobs/%s" % original["id"])
        retained = json.loads(run(*lost))
        pt.check("receipt survives eviction without submitting a replacement",
                 status == 404 and retained == dict(id=original["id"], state="ok"), (status, retained))
    finally:
        peer.close()


def x86(args, tmp, k):
    import hashlib
    import secrets
    server, port = image_server(tmp)
    url = "http://10.0.2.2:%d/" % port
    with open(os.path.join(tmp, "www", "bundle.tar.gz"), "rb") as f:
        bundle_sha = hashlib.sha256(f.read()).hexdigest()
    password_hash = scrypt_hash(secrets.token_urlsafe(18))
    image = rootfs(tmp, "x86_64", k, rc=True, panel=(password_hash, PANEL_RC % (url, url, bundle_sha)))
    log = os.path.join(tmp, "serial.log")
    kvm = os.path.exists("/dev/kvm") and not args.tcg
    argv = ["qemu-system-x86_64", "-display", "none", "-m", "1G", "-smp", "2",
            "-cdrom", os.path.join(ROOT, "nos.iso"), "-serial", "file:" + log,
            "-drive", "file=%s,format=raw,id=drive0,if=none" % image,
            "-device", "virtio-blk-pci,drive=drive0,disable-legacy=on,disable-modern=off",
            "-device", "virtio-net-pci,netdev=net0,disable-legacy=on,disable-modern=off",
            "-netdev", "user,id=net0,hostfwd=tcp::%d-:%d" % (PORT, PORT),
            # TCG's CPU has no RDRAND: the pool's source, without which no
            # key is made and no handshake done
            "-device", "virtio-rng-pci"]
    # Under TCG, -cpu max: the default CPU has no AMD-V for hv's guests.
    argv += ["-enable-kvm", "-cpu", "host"] if kvm else ["-cpu", "max"]
    p = subprocess.Popen(argv, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        if not pt.check("boots", pt.wait_log(log, "boot: complete", 400)):
            return
        if not pt.check("/etc/rc loads the module and starts the API", pt.wait_log(log, "api: serving port", 120)):
            shutil.copy(log, os.path.join(ROOT, "out", "api-test-x86-serial.log"))
            return
        found = re.search(r"api: serving port \d+ .*?host key ([0-9a-f]{64})", open(log, errors="replace").read())
        if not pt.check("the host's key is in the log", found):
            shutil.copy(log, os.path.join(ROOT, "out", "api-test-x86-serial.log"))
            return
        pin = found.group(1)
        time.sleep(3)
        common(k, pin, "x86_64")
        panel_key = panel_checks(k, pin, log)
        vm_checks(k, pin, port)
        fw_checks(k, pin)
        placement_checks(tmp, k, pin)
        pt.check("nothing panicked", "PANIC" not in open(log, errors="replace").read())
        a = client(k, "admin", pin)
        a.request("POST", "/v1/call/system/power_off")
        a.close()
        try:
            p.wait(120)
        except subprocess.TimeoutExpired:
            pass
        if pt.check("nos powers off, its root written back", p.poll() is not None):
            panel_files(tmp, image, pin, panel_key, password_hash, bundle_sha)
        else:
            return

        # Booted again from the same root: /etc/rc's api panel create finds
        # the panel's VM there, off, and starts it -- what it does at every
        # boot after the first
        log = os.path.join(tmp, "serial2.log")
        argv[argv.index("-serial") + 1] = "file:" + log
        p = subprocess.Popen(argv, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if not pt.check("boots again from the same root", pt.wait_log(log, "api: serving port", 400)):
            return
        found = None
        end = time.time() + 120
        while time.time() < end and not found:
            found = re.search(r"api: the panel's VM is there -- being started: job (\d+)",
                              open(log, errors="replace").read())
            time.sleep(1)
        text = open(log, errors="replace").read()
        pt.check("/etc/rc's api panel create finds the panel's VM there, makes nothing, and starts it",
                 found and "the panel's VM is being made" not in text,
                 [line for line in text.splitlines() if "api" in line][-8:])
        if found:
            a = client(k, "admin", pin)
            rec = None
            end = time.time() + 120
            while time.time() < end:
                _, _, rec = a.request("GET", "/v1/jobs/%s" % found.group(1))
                if rec.get("state") == "done":
                    break
                time.sleep(1)
            pt.check("which starts it: a vm start that ends ok", rec is not None and rec.get("method") == "start"
                     and rec.get("status") == "ok", rec)
            if binary := os.environ.get("NOSCTL_BIN"):
                command_prefix = [binary, "--config", os.path.join(tmp, "nosctl.toml"), "--timeout", "60"]
                result = json.loads(subprocess.check_output([*command_prefix, "operation", "resume", "77002"],
                                                          timeout=70, text=True))
                held = json.loads(subprocess.check_output([*command_prefix, "db", "scan", "control", "--prefix",
                                                           "reservations/"], timeout=70, text=True))
                pt.check("the create receipt survives job history loss and releases both claims",
                         result["status"] == "ok" and not held["entries"], (result, held))
                copy = json.loads(subprocess.check_output([*command_prefix, "db", "get", "restored",
                                                         "user/slots"], timeout=70, text=True))
                pt.check("catalog and restored data survive a second boot", int(copy["as_u64"]) == 4, copy)
                for name in ("control", "extra"):
                    entry = subprocess.check_output([binary, "--config", os.path.join(tmp, "nosctl.toml"),
                        "--timeout", "60", "db", "get", name, "user/test"], timeout=70, text=True)
                    pt.check("RDB restores " + name + " from its own log after reboot", json.loads(entry)["value"] == name, entry)
                result = json.loads(subprocess.check_output([binary, "--config", os.path.join(tmp, "nosctl.toml"),
                    "--timeout", "60", "db", "shard", "scan", "cells"], timeout=70, text=True))
                rounds = int(os.environ.get("NOSCTL_SHARD_ROUNDS", "0"))
                expected = {"control": 65 - rounds % 2, "extra": 135 + rounds % 2}
                pt.check("both shard balances and the decision sequence survive reboot",
                         result["sequence"] == 3 + rounds and len(result["entries"]) == 2 and
                         {r["shard"]: int(r["value"]) for r in result["entries"]} == expected, result)
            a.request("POST", "/v1/call/system/power_off")
            a.close()
            try:
                p.wait(120)
            except subprocess.TimeoutExpired:
                pass
        pt.check("nothing panicked the second time", "PANIC" not in open(log, errors="replace").read())

        # A smaller machine must not join with a smaller replicated quota.
        # Boot the same two databases with too little snapshot space.
        if os.environ.get("NOSCTL_BIN") and p.poll() is not None:
            log = os.path.join(tmp, "serial-small.log")
            argv[argv.index("-serial") + 1] = "file:" + log
            argv[argv.index("-m") + 1] = "256M"
            p = subprocess.Popen(argv, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            if not pt.check("small host reports its RDB snapshot constraint",
                            pt.wait_log(log, "rdb extra: need", 180)):
                return
            time.sleep(2)
            a = client(k, "admin", pin)
            status, _, listing = a.request("POST", "/v1/call/rdb/list", {})
            rows = listing.get("databases", [])
            pt.check("all slots stay stopped with explicit snapshot limits", status == 200 and len(rows) == 3 and
                     all(row["stopped"] and int(row["snapshot_limit"]) < int(row["snapshot_required"])
                         for row in rows), listing)
            status, _, _ = a.request("POST", "/v1/call/rdb/init", {"name": "control"})
            pt.check("an undersized server cannot bootstrap a database", status == 409, status)
            a.close()
            pt.check("nothing panicked on the small host", "PANIC" not in open(log, errors="replace").read())
    finally:
        server.shutdown()
        stop(p)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--arch", choices=("aarch64", "x86_64"), default="aarch64")
    ap.add_argument("--tcg", action="store_true")
    args = ap.parse_args()
    modules = ["api", "modtest", "sshd"]
    if args.arch == "x86_64":
        modules.append("hv")
        if os.environ.get("NOSCTL_BIN"):
            modules.extend(["ipcnet", "cluster", "rdb", "control", "vnet", "nbs-mds"])
    for m in modules:
        if not os.path.exists(pt.module_path(args.arch, m)):
            sys.exit("no %s -- make modules%s first" % (pt.module_path(args.arch, m),
                                                       " ARCH=aarch64" if args.arch == "aarch64" else ""))
    tmp = tempfile.mkdtemp(prefix="nos-api-")
    try:
        k = keys(os.path.join(tmp, "keys"))
        (arm64 if args.arch == "aarch64" else x86)(args, tmp, k)
    finally:
        # A failure's serial log kept, wherever the run failed: what the
        # checks print of it is theirs, and a module that did not load says
        # why only there
        log = os.path.join(tmp, "serial.log")
        if pt.failures and os.path.exists(log):
            kept = os.path.join(ROOT, "out", "api-test-%s-serial.log" % args.arch)
            shutil.copy(log, kept)
            print("api-test: the serial log is in %s" % kept)
        shutil.rmtree(tmp, ignore_errors=True)
    print()
    print("api-test: " + ("OK (%s)" % args.arch if not pt.failures else "FAILED: " + ", ".join(pt.failures)))
    return 0 if not pt.failures else 1


if __name__ == "__main__":
    sys.exit(main())
