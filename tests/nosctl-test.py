#!/usr/bin/env python3
"""Run the native binary against up to ten pinned TLS servers with independent identities."""
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import pty
import select
import ssl
import subprocess
import tempfile
import termios
import threading
import time

import nosctl_fixture as wire

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("NOSCTL_BIN", ROOT / "out/nosctl/debug/nosctl")).resolve()
CLUSTER = "af" * 16
DESCRIPTORS = {}
for path in (ROOT / "src/crates").rglob("*.descriptor.json"):
    desc = json.loads(path.read_text())
    DESCRIPTORS[desc["provider"]] = desc
WRITES = []
PROBES = []
NODES = {}
ENV = {k: v for k, v in os.environ.items() if not k.startswith("NOSCTL_")}


def cli(*args, code=0, env=None):
    r = subprocess.run([BIN, *args], env=env or ENV, timeout=15, capture_output=True, text=True)
    assert r.returncode == code, (args, r.returncode, r.stdout, r.stderr)
    return r.stdout


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def send(self, body, code=200):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        node = self.server
        node.requests += 1
        if self.path == "/v1/host":
            self.send(dict(api=node.version, key=node.pin, id=node.identity, arch="x86_64", version="test",
                           client=dict(name="operator", role=node.role)))
        elif self.path == "/v1/providers":
            self.send(dict(providers=[
                dict(name=p, methods=[dict(name=k, kind=v["kind"]) for k, v in desc["methods"].items()
                                      if node.role == "admin" or v["kind"] == "read"])
                for p, desc in DESCRIPTORS.items() if p != "vm" or node.compute]))
        elif self.path.startswith("/v1/providers/"):
            self.send(DESCRIPTORS[self.path.split("/")[-1]])
        elif self.path.startswith("/v1/jobs/"):
            self.send(dict(state="done", status="ok", notes=[dict(seq=0, text="done")], notes_next=2))
        elif self.path.startswith("/v1/stream"):
            key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
            self.send_response(101)
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
            self.end_headers()
            frame = b'{"data":{"text":"guest-ready"}}'
            self.wfile.write(bytes([0x81, len(frame)]) + frame)
            self.close_connection = True
            if node.bad_frame:
                time.sleep(0.1)
                self.wfile.write(bytes([0x81, 0x80]))
            else:
                self.rfile.read(2)
        else:
            self.send({}, 404)

    def do_POST(self):
        route, p, m = self.path.split("/")[2:]
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        n = self.server
        if (p, m) == ("cluster", "status"):
            self.send(dict(cluster_id=n.cluster, member=n.member, node=n.index, stopped=None,
                           this_host=dict(name=n.name, serving=True, key=n.ipc, ip="192.0.2.1", port=None)))
        elif (p, m) == ("cluster", "inventory"):
            if not n.quorum:
                self.send(dict(error="no quorum"), 503)
                return
            self.send(dict(cluster_id=n.cluster, applied=3, confirmed=True, invitations=[], hosts=[
                dict(name=x.name, node=x.index, vote="voter", leader=x.index == 1, maintenance=x.maintenance, key=x.ipc)
                for x in NODES.values() if x.member]))
        elif (p, m) == ("system", "info"):
            self.send(dict(boot_id=n.boot, cpus=4, log_level=n.level))
        elif (p, m) == ("system", "set_log_level"):
            n.level = body["level"]
            WRITES.append((n.name, p, m, body))
            self.send(dict(log_level=n.level))
        elif (p, m) == ("vm", "forwards"):
            self.send(dict(forwards=[]))
        elif (p, m) == ("system", "memory"):
            self.send(dict(total_bytes=1 << 30))
        elif (p, m) == ("vm", "capacity"):
            PROBES.append((n.name, body))
            if not n.compute:
                self.send(dict(error="not a compute node"), 404)
                return
            fit = dict(cpus=8, available_cpus=n.room, assigned_vcpus=8-n.room, required_cpus=body.get("cpus", 1),
                       free_bytes=n.ram << 20, memory_bytes=8192 << 20, required_bytes=body.get("memory_mib", 1024) << 20,
                       vms_listed=1, vms_max=32)
            if "name" in body:
                if n.maintenance_on_check:
                    n.maintenance = True
                if n.missing_image:
                    self.send(dict(error="no image here"), 409)
                    return
                fit.update(folder="/vms/" + body["name"], disk_free_bytes=n.disk << 30,
                           disk_bytes=128 << 30, disk_required_bytes=body.get("size_bytes", 1 << 30))
            self.send(fit)
        elif (p, m) == ("fs", "mounts"):
            self.send(dict(mounts=[dict(path="/", read_only=True), dict(path="/vms", read_only=n.readonly)]))
        elif (p, m) == ("vm", "list"):
            self.send(dict(vms=n.vms))
        elif (p, m) == ("vm", "get"):
            self.send(dict(vm=next(v for v in n.vms if v["name"] == body["name"])))
        elif (p, m) == ("cluster", "invite"):
            WRITES.append((n.name, p, m, body))
            self.send(dict(id="18446744073709551614", token="opaque"))
        elif (p, m) == ("cluster", "join"):
            assert body == {"token": "opaque"}
            n.member = True
            WRITES.append((n.name, p, m, {}))
            self.send(dict(id=23), 202)
        elif p in ("nbs", "vnet") and m == "status":
            self.send(dict(member=True, stopped=None))
        else:
            WRITES.append((n.name, p, m, body))
            if n.drop:
                self.close_connection = True
            elif route == "jobs":
                self.send(dict(id="18446744073709551615"), 202)
            else:
                self.send(body)


def start(dirpath, name, index):
    wire.keygen(name, dirpath)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.minimum_version = ssl.TLSVersion.TLSv1_3
    tls.load_cert_chain(dirpath / (name + ".crt"), dirpath / (name + ".key"))
    tls.load_verify_locations(cafile=dirpath / "operator.crt")
    tls.verify_mode = ssl.CERT_REQUIRED
    s = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    s.socket = tls.wrap_socket(s.socket, server_side=True)
    s.pin = wire.fingerprint(wire.pem_cert(dirpath / (name + ".crt")))
    s.ipc = ("%02x" % index) * 32
    s.cluster, s.name, s.index = CLUSTER, name, index
    s.identity, s.boot = "host-" + name, "boot-" + name
    s.role, s.requests, s.member, s.quorum = "admin", 0, index != 3, True
    s.level = s.version = 1
    s.room, s.ram, s.disk = 8, 8192, 128
    s.maintenance = s.maintenance_on_check = s.missing_image = s.readonly = False
    s.compute, s.drop, s.bad_frame = True, False, False
    s.vms = [dict(name="shared" if index < 3 else "unique", uuid="uuid-" + name, state="off", cpus=2, memory_mib=512)]
    NODES[name] = s
    threading.Thread(target=s.serve_forever, daemon=True).start()
    return s


def console(node, env, bad_frame):
    node.bad_frame = bad_frame
    master, slave = pty.openpty()
    saved = termios.tcgetattr(slave)
    proc = subprocess.Popen([BIN, "vm", "console", "shared"], stdin=slave, stdout=slave, stderr=slave, env=env)
    try:
        assert select.select([master], [], [], 5)[0]
        first = os.read(master, 2048)
        assert b"guest-ready" in first, first
        if not bad_frame:
            os.write(master, b"\x1d")
        assert proc.wait(timeout=5) == (2 if bad_frame else 0)
        restored = termios.tcgetattr(slave)
        # Darwin sets PENDIN when canonical processing resumes on a PTY.
        for mode in (saved, restored):
            mode[3] &= ~getattr(termios, "PENDIN", 0)
        assert restored == saved, (restored, saved)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(slave)
        os.close(master)


def placement(d, a, b, c):
    create = ["vm", "create", "allocated", "--file", "/images/raw.img", "--cpus", "2",
              "--memory", "2GiB", "--size", "10GiB", "--numa-node", "0"]
    def plan(*extra):
        PROBES.clear()
        return json.loads(cli(*create, "--dry-run", *extra))

    def checked():
        return sorted(name for name, body in PROBES if "name" in body)

    a.room, b.ram, c.room = 1, 128, 6
    result = plan()
    assert result["node"] == "c" and checked() == ["c"] and not WRITES, result
    assert len(result["rejected"]) == 2 and result["computeFits"] == 1
    assert all(v == dict(cpus=2, memory_mib=2048, node=0) for _, v in PROBES if "name" not in v)
    a.room, b.ram = 8, 4096
    a.compute, b.role = False, "read"
    assert plan()["node"] == "c" and checked() == ["c"]
    a.compute, b.role = True, "admin"
    assert plan()["node"] == "a" and checked() == ["a", "c"]
    assert plan("--placement", "pack")["node"] == "b" and checked() == ["b", "c"]
    a.maintenance = True
    assert plan()["node"] == "c" and all(n != "a" for n, _ in PROBES)
    a.maintenance = False
    a.disk, c.missing_image = 1, True
    result = plan()
    assert result["node"] == "b" and checked() == ["a", "b", "c"]
    b.readonly = True
    cli(*create, code=1)
    refused = json.loads(cli(*create, "--dry-run", code=1))
    assert refused["node"] is None and len(refused["rejected"]) == 3 and not WRITES
    b.readonly, c.missing_image, a.disk = False, False, 128
    a.maintenance_on_check = True
    cli(*create, code=2)
    a.maintenance = a.maintenance_on_check = False
    cli(*create, "--placement", "random", code=2)
    cli(*create, "--onto", "disk:local", code=2)
    assert not WRITES

    # Ten hosts, two full checks even when all ten have room. Only the
    # chosen owner receives the URL and the guest's private user data.
    extra = [start(d, name, i) for i, name in enumerate("defghij", 4)]
    for node in extra:
        node.room = 4
        cli("config", "add-host", node.name, "--endpoint", "https://127.0.0.1:%s" % node.server_port, "--pin", node.pin)
    private = d / "user-data"
    private.write_text("private-input")
    PROBES.clear()
    url = "https://example.org/a.raw?private-url"
    result = json.loads(cli("vm", "create", "allocated", "--url", url, "--user-data-file", private,
                            "--memory", "2GiB", "--cpus", "2", "--start", "--no-wait"))
    assert result["node"] == "a" and result["handle"].startswith("a/")
    assert len(PROBES) == 12 and checked() == ["a", "c"], PROBES
    assert "private" not in str(PROBES) and all("url" not in v and "user_data" not in v for _, v in PROBES)
    assert WRITES == [("a", "vm", "create", dict(name="allocated", cpus=2, memory_mib=2048, url=url,
                                                 user_data="private-input", start=True, check_capacity=True))]
    print("automatic placement: 10 compute probes, 2 detailed checks, 1 create")
    WRITES.clear()
    for node in extra:
        node.member = False
    a.drop = True
    cli(*create, code=4)
    assert len(WRITES) == 1 and WRITES[0][:3] == ("a", "vm", "create")
    WRITES.clear()
    a.drop = False
    PROBES.clear()


def test(d):
    ENV["NOSCTL_CONFIG"] = str(d / "config.toml")
    pin = cli("keygen", "operator", d).split()[0]
    cert, key = d / "operator.crt", d / "operator.key"
    assert pin == wire.fingerprint(wire.pem_cert(cert)) == cli("fingerprint", cert).strip()
    cli("keygen", "operator", d, code=2)
    assert key.stat().st_mode & 0o077 == 0
    cli("config", "create-context", "lab", "--cert", cert, "--key", key)
    cli("config", "use-context", "lab")
    a, b, c = [start(d, name, i) for i, name in enumerate("abc", 1)]
    direct = dict(ENV, NOSCTL_CERT=str(cert), NOSCTL_KEY=str(key), NOSCTL_PIN=a.pin, NOSCTL_PORT=str(a.server_port))
    cli("host", env=dict(direct, NOSCTL_PIN="00" * 32), code=2)
    assert not a.requests
    direct_flags = ["--host", "127.0.0.1", "--port", str(a.server_port), "--cert", cert, "--key", key, "--pin", a.pin]
    assert "shared" in cli("vm", "list", env=direct)
    assert json.loads(cli(*direct_flags, "host"))["id"] == a.identity
    assert json.loads(cli(*direct_flags, "describe", "vm"))["provider"] == "vm"
    assert json.loads(cli(*direct_flags, "call", "system", "info"))["cpus"] == 4
    cli(*direct_flags, "vm", "create", "legacy", "https://example.org/a.raw", '{"cpus":2}')
    assert WRITES.pop() == ("a", "vm", "create", dict(name="legacy", url="https://example.org/a.raw", cpus=2))
    cli(*direct_flags, "vm", "clone", "legacy", "copy")
    assert WRITES.pop() == ("a", "vm", "clone", dict(name="legacy", to="copy"))
    cli(*direct_flags, "vm", "stop", "copy", '{"secs":0}')
    assert WRITES.pop() == ("a", "vm", "stop", dict(name="copy", secs=0))
    cli(*direct_flags, "vm", "stop", "copy", '{"secs":1,"secs":2}', code=2)
    assert not WRITES
    assert json.loads(cli("stream", "metrics", "0.2", env=direct))["data"]["text"] == "guest-ready"
    console(a, direct, False)
    console(a, direct, True)
    for n in (a, b, c):
        cli("config", "add-host", n.name, "--endpoint", "https://127.0.0.1:%s" % n.server_port,
            "--pin", n.pin, *(["--seed"] if n != c else []))
    assert "opaque" not in cli("config", "view")
    assert (d / "config.toml").stat().st_mode & 0o077 == 0
    cli("node", "join", "c", "--via", "a", "--dry-run")
    assert not WRITES
    for _ in range(2):
        cli("node", "join", "c", "--via", "a")
    assert [w[2] for w in WRITES] == ["invite", "join"]
    WRITES.clear()
    placement(d, a, b, c)
    a.quorum = False
    nodes = json.loads(cli("nodes", "-o", "json"))
    assert nodes["complete"] and [n["name"] for n in nodes["items"]] == list("abc")
    a.quorum = True
    rows = json.loads(cli("vm", "list", "-o", "json"))
    assert [v["owner"] for v in rows["items"]] == list("abc")
    filtered = json.loads(cli("vm", "list", "--selector", "owner=c,state=off", "-o", "json"))
    assert [v["name"] for v in filtered["items"]] == ["unique"]
    cli("vm", "list", "--selector", "state=off,state=running", code=2)
    assert len(json.loads(cli("--selector", "state=off", "vm", "list", "-o", "json"))["items"]) == 3
    cli("vm", "stop", "shared", code=2)
    c.vms[0]["state"] = "running"
    migration = json.loads(cli("vm", "migrate", "unique", "--from", "c", "--to", "a", "--cold", "--dry-run"))
    assert migration["params"] == dict(name="unique", host="a", cold=True, expected_uuid="uuid-c")
    b.cluster = "00" * 16
    cli("nodes", "--via", "b", code=2)
    cli("vm", "stop", "unique", code=3)
    b.cluster = CLUSTER
    b.compute = False
    cli("nodes")
    cli("vm", "list", code=3)
    b.compute = True
    b.version = 2
    cli("nodes", code=3)
    cli("vm", "start", "shared", "--node", "b", code=2)
    b.version = 1
    b.role = "read"
    cli("vm", "stop", "shared", "--node", "b", code=1)
    b.role = "admin"
    cli("vm", "delete", "shared", "--node", "a", "--confirm", "other", code=2)
    cli("vm", "create", "guest", "--node", "a", "--file", "/images/raw.img", "--url", "http://example.org", code=2)
    cli("vm", "create", "guest", "--node", "a", "--file", "/images/raw.img", "--dry-run")
    assert not WRITES
    r = json.loads(cli("vm", "stop", "unique", "--no-wait"))
    assert WRITES.pop() == ("c", "vm", "stop", {"name": "unique", "expected_uuid": "uuid-c"})
    cli("wait", r["handle"])
    c.boot = "later"
    cli("cancel", r["handle"], code=2)
    assert not WRITES
    cli("vm", "create", "guest", "--node", "a", "--image", "nbs:debian", "--onto", "nbs:root",
        "--memory", "8GiB", "--cpus", "4", "--numa-node", "0", "--start")
    assert not PROBES
    assert WRITES.pop()[3] == dict(name="guest", image="nbs:debian", onto="nbs:root", memory_mib=8192, cpus=4, node=0, start=True)
    cli("forward", "add", "unique", "--port", "8443", "--guest-port", "443")
    assert WRITES.pop() == ("c", "vm", "forward_add", dict(name="unique", port=8443, guest_port=443))
    cli("nbs", "volume", "create", "data", "--size", "40GiB", "--via", "b")
    assert WRITES.pop() == ("b", "nbs", "volume_create", dict(name="data", size_mib=40960))
    cli("vnet", "firewall", "rule", "add", "web", "allow in tcp 443", "--via", "b")
    assert WRITES.pop()[2] == "firewall_add"
    settings = d / "settings.toml"
    settings.write_text("log_level = 3\n")
    for action in ("diff", "apply", "apply"):
        result = json.loads(cli("node", "config", action, "b", "-f", settings))
    assert not result["change"] and WRITES == [("b", "system", "set_log_level", dict(level=3))]
    WRITES.clear()
    check = json.loads(cli("node", "remove", "c", "--dry-run", code=1))
    assert check["blockers"] and not check["safeToRemove"]
    assert not WRITES
    a.drop = True
    cli("vm", "stop", "shared", "--node", "a", code=4)
    assert len(WRITES) == 1
    WRITES.clear()
    b.shutdown()
    b.server_close()
    partial = json.loads(cli("vm", "list", "-o", "json", code=3))
    assert not partial["complete"] and [e["node"] for e in partial["errors"]] == ["b"]
    cli("vm", "start", "unique", code=3)
    assert not WRITES
    print("nosctl TLS, console, inventory and write routing OK")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        try:
            test(Path(work))
        finally:
            for server in NODES.values():
                server.shutdown()
                server.server_close()
