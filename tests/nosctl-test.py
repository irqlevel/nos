#!/usr/bin/env python3
"""Run the native binary against up to ten pinned TLS servers with independent identities."""
import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import pty
import select
import socket
import ssl
import struct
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
GROUPS = {p: dict(holds=[], removed=set()) for p in ("nbs", "vnet")}
VOLUMES = [dict(name="root", volume=1, kind="volume", health="ok", generation=3, writer="c", readers=[], size=64),
           dict(name="snap", volume=2, kind="snapshot", readers=[], size=64)]
NETWORKS = []
FABRIC = "f1" * 16
STORAGE = "ab" * 16
DISK = {"next_volume": 9, "volume": None}
VOLUME_WRITES = []
POLICY = {"id": 7, "name": "edge", "in": "deny", "out": "allow", "revision": 1, "rules": []}
POLICY_WRITES = []
CONTROL = "a1" * 16
DB_MEMBERS = set()
JOURNAL = {}
CHECKPOINTS = []
LEASE = {}
RENEWALS = []
SHARD_IDS = {"east": "b1" * 16, "west": "c1" * 16}
PARTITIONS = {"control": JOURNAL, "east": {}, "west": {}}
SHARD_STEPS = []
SHARD_LOSS = []
SHARD_LOCK = threading.Lock()
SHARD_RACE = {}

RETIRED = []
PORT = dict(id=29, vni=11, generation=4, node=3, vm="uuid-c")
BINDING = dict(firewall_id=7)
PORT_WRITES = []


def table_revision():
    return POLICY["revision"] + len(NETWORKS) + len(PORT_WRITES)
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
        if getattr(node, "api_down", False):
            self.close_connection = True
            return
        if self.path == "/v1/host":
            self.send(dict(api=node.version, key=node.pin, id=node.identity, arch="x86_64", version="test",
                           client=dict(name="operator", role=node.role)))
        elif self.path == "/v1/providers":
            self.send(dict(providers=[
                dict(name=p, methods=[dict(name=k, kind=v["kind"]) for k, v in desc["methods"].items()
                                      if (node.role == "admin" or v["kind"] == "read")
                                      and not (k == "volume_clone_fresh" and getattr(node, "old_mds", False))])
                for p, desc in DESCRIPTORS.items() if p != "vm" or node.compute]))
        elif self.path.startswith("/v1/providers/"):
            self.send(DESCRIPTORS[self.path.split("/")[-1]])
        elif self.path.startswith("/v1/jobs/"):
            if getattr(node, "slow_job", False):
                node.slow_job = False
                time.sleep(11)
            provider, method = getattr(node, "job", ("vm", "unknown"))
            self.send(dict(id=self.path.split("/")[3].split("?")[0], provider=provider, method=method,
                           state="done", status="ok", result=dict(volume=8), notes=[dict(seq=0, text="done")], notes_next=2))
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
        if route == "jobs":
            n.job = (p, m)
        if (p, m) == ("cluster", "status"):
            self.send(dict(cluster_id=n.cluster, cluster="lab", member=n.member, node=n.index, stopped=None,
                           this_host=dict(name=n.name, serving=True, key=n.ipc, ip="192.0.2.1", port=None)))
        elif (p, m) == ("cluster", "init"):
            assert body == {"name": "lab"} and not n.member
            n.member = True
            WRITES.append((n.name, p, m, body))
            # Commit but lose the only reply.
            self.close_connection = True
            return
        elif (p, m) == ("cluster", "inventory"):
            if not n.quorum:
                self.send(dict(error="no quorum"), 503)
                return
            self.send(dict(cluster_id=n.cluster, applied=getattr(n, "applied", 3), confirmed=True, stable=True,
                           retired=RETIRED, invitations=getattr(n, "invitations", []), hosts=[
                dict(name=x.name, node=x.index, vote=getattr(x, "vote", "voter"), leader=x.index == 1, maintenance=x.maintenance, key=x.ipc,
                     drain_ticket=x.ticket)
                for x in NODES.values() if x.member]))
        elif (p, m) == ("rdb", "list"):
            joining = getattr(n, "joining", False) and n.name not in DB_MEMBERS
            self.send(dict(databases=[dict(name="control", member=n.name in DB_MEMBERS or joining,
                                           stopped=False, joining=joining, snapshot_required=20,
                                           snapshot_limit=getattr(n, "limit", 30),
                                           group_id=CONTROL if n.name in DB_MEMBERS or joining else None)]
                           + getattr(n, "late_slots", [])))
        elif (p, m) == ("rdb", "status") and body["name"] in SHARD_IDS:
            if body["name"] == "east" and getattr(n, "moved", False):
                if n.name == "a":
                    return self.send(dict(error="not a member"), 409)
                return self.send(dict(name="east", group_id="ee" * 16, confirmed=True, stable=True,
                                      member=n.index, hosts=[dict(host=n.name, vote="voter", member=n.index)]))
            self.send(dict(name=body["name"], group_id=SHARD_IDS[body["name"]], confirmed=True, stable=True,
                           member=n.index, hosts=[dict(host=n.name, vote="voter", member=n.index)]))
        elif (p, m) == ("rdb", "status"):
            if n.name not in DB_MEMBERS:
                return self.send(dict(error="not a member"), 409)
            self.send(dict(name="control", group_id=n.control, confirmed=True, stable=True, member=n.index,
                           hosts=[dict(host=h, vote="voter", member=NODES[h].index) for h in sorted(DB_MEMBERS)]))
        elif (p, m) == ("rdb", "init"):
            assert n.name not in DB_MEMBERS
            DB_MEMBERS.add(n.name)
            WRITES.append((n.name, p, m, body))
            if getattr(n, "lose_control", False):
                self.close_connection = True
                return
            self.send(dict(group_id=CONTROL))
        elif p == "rdb" and m in ("member_add", "member_remove"):
            assert body["group_id"] == CONTROL
            WRITES.append((n.name, p, m, body))
            if m == "member_add":
                DB_MEMBERS.add(body["host"])
                self.send(dict(id=23), 202)
            else:
                assert body["member"] == NODES[body["host"]].index
                DB_MEMBERS.remove(body["host"])
                if getattr(n, "lost_rdb_leave", False):
                    n.lost_rdb_leave = False
                    self.close_connection = True
                    return
                self.send(dict(member=body["member"]))
        elif (p, m) == ("rdb", "placement") and body["action"] == "move":
            name = body["vm"]
            state = JOURNAL["desired/" + name]
            assert state["modified"] == body["expected"] and state["value"] == "running"
            state.update(modified=62, value="moving")
            JOURNAL["moving/" + name] = dict(key="moving/" + name, value=body["value"], modified=62)
            WRITES.append((n.name, p, m, body))
            self.send(dict(revision=62, matched=True))
        elif (p, m) == ("vmctl", "settle"):
            name = body["name"]
            next_doc = JOURNAL.pop("moving/" + name)
            assert body["expected"] == 62 and json.loads(next_doc["value"])["last_move"] == body["move_id"]
            assert json.loads(next_doc["value"])["host"] == n.name
            JOURNAL["resources/vm/" + name].update(value=next_doc["value"], modified=63)
            JOURNAL["desired/" + name].update(value="running", modified=63)
            WRITES.append((n.name, p, m, body))
            self.close_connection = True
            return
        elif (p, m) == ("rdb", "placement"):
            decision = JOURNAL["desired/ha"]
            assert body["expected"] == decision["modified"]
            if body["action"] == "power":
                owner = "standby-" if decision["value"].startswith("standby-") else ""
                decision.update(modified=decision["modified"] + 1, value=owner + body["power"])
                WRITES.append((n.name, p, m, body))
                return self.send(dict(revision=decision["modified"], matched=True, changed=1))
            if body["action"] == "relocate":
                assert body["host"] == "b" and decision["value"] == "stopped"
                decision.update(modified=decision["modified"] + 1, value="standby-" + body["power"])
                JOURNAL["relocations/ha"] = dict(key="relocations/ha", modified=decision["modified"], value=body["uuid"])
                WRITES.append((n.name, p, m, body))
                return self.send(dict(revision=decision["modified"], matched=True, changed=1))
            assert body["controller_epoch"] == LEASE["epoch"]
            if body["action"] == "freeze":
                assert decision["value"] == "running"
                decision["value"] = "fencing"
            else:
                assert decision["value"] == "fencing" and body["action"] == "transfer"
                assert body["proof"] == "independent-power-off"
                decision["value"] = "standby-running"
            decision["modified"] += 1
            self.send(dict(revision=decision["modified"], matched=True, changed=1))
        elif p == "vmctl" and m in ("submit", "receipt"):
            assert body["control_group"] == CONTROL
            key = tuple(body[k] for k in ("claim_rev", "operation_id", "owner_boot", "name"))
            if m == "submit":
                assert body["owner_boot"] == n.boot and "url" in body
                if getattr(n, "before_post", False):
                    self.close_connection = True
                    return
                assert not hasattr(n, "claim") or n.claim[0] < key[0]
                n.claim = key
                n.accepted = 1222
                n.job = ("vm", "create")
                WRITES.append((n.name, "vm", "create", body))
                if n.drop:
                    self.close_connection = True
                    return
                return self.send(dict(id=n.accepted, state="queued"))
            if key != n.claim:
                if body["seal"] and key[0] > n.claim[0]:
                    n.claim, n.accepted = key, 0
                else:
                    return self.send(dict(state="missing", id=0))
            return self.send(dict(id=n.accepted, state="ok" if n.accepted else "absent"))
        elif p == "vmctl" and m in ("settings_check", "settings_apply"):
            assert n.name == "b" and body["name"] == "shared"
            if body.get("uuid", "uuid-b") != "uuid-b":
                return self.send(dict(error="wrong VM"), 409)
            if m == "settings_apply":
                assert body["config_sha256"] == n.file_version and n.phase == "off"
                n.file_version, n.vcpus = "22"*32, body["cpus"]
                WRITES.append((n.name, p, m, body))
                self.close_connection = True
                return
            same = n.vcpus == body.get("cpus", n.vcpus)
            self.send(dict(name="shared", uuid="uuid-b", cpus=n.vcpus, memory_mib=512, state=n.phase,
                           live_cpus=n.active_cpus, live_memory_mib=512, config_sha256=n.file_version,
                           proposed_sha256=n.file_version if same else "22"*32))
        elif p == "vmctl" and m in ("forward_check", "forward_apply"):
            pin = dict(name="shared", uuid="uuid-b", port=8080)
            if n.name != "b" or any(body.get(k) != v for k, v in pin.items()):
                return self.send(dict(error="wrong owner or UUID"), 409)
            if m == "forward_apply":
                assert body["config_sha256"] == "11" * 32 and body["guest_port"] == 80
                WRITES.append((n.name, p, m, body))
                n.forwarded = True
                self.close_connection = True
                return
            saved = getattr(n, "forwarded", False)
            running = getattr(n, "published", False)
            self.send(dict(pin, config_sha256=("22" if saved else "11") * 32, running=running,
                           saved=80 if saved else None, listener=80 if running else None))
        elif (p, m) == ("vmctl", "quiesce"):
            assert body["expected"] == JOURNAL["desired/ha"]["modified"]
            WRITES.append((n.name, p, m, body))
            self.send(dict(ok=True))
        elif (p, m) == ("vmctl", "control"):
            assert body["group_id"] == CONTROL
            self.send(dict(group_id=CONTROL, cluster_id=CLUSTER, node=n.index, via="b", member=2))
        elif (p, m) == ("vmctl", "power"):
            assert n.name == "b" and body["controller_epoch"] == LEASE["epoch"] and body["start"]
            assert body["expected"] == JOURNAL["desired/ha"]["modified"]
            assert JOURNAL["desired/ha"]["value"] == "standby-running"
            vm = next(x for x in n.vms if x["name"] == "ha")
            assert vm["state"] == "off"
            vm["state"] = "running"
            WRITES.append((n.name, p, m, body))
            self.send(dict(id=456), 202)
        elif (p, m) == ("rdb", "lease"):
            assert body["group_id"] == CONTROL and body["lease"] in ("nosctl-controller", "nosctl-observer")
            if body["action"] == "grant":
                if LEASE:
                    return self.send(dict(error="busy"), 409)
                LEASE.update(owner=body["owner"], epoch=len(CHECKPOINTS) + 1, name=body["lease"])
            else:
                assert LEASE["owner"] == body["owner"] and body["expected"] == LEASE["epoch"]
            self.send(dict(matched=True, revision=LEASE["epoch"], epoch=LEASE["epoch"]))
            if body["action"] == "renew":
                RENEWALS.append(LEASE["epoch"])
            if body["action"] == "revoke":
                LEASE.clear()
        elif (p, m) == ("rdb", "shard_txn"):
            group = body["name"]
            assert body["group_id"] == SHARD_IDS.get(group, CONTROL)
            store = PARTITIONS[group]
            changes = json.loads(body["program"])["changes"]
            if group == "control" and changes[0]["key"] == "shards/maps/bank":
                barrier = SHARD_RACE.get(changes[0]["revision"])
                if barrier:
                    barrier.wait()
            with SHARD_LOCK:
                if not all(c["revision"] == store.get(c["key"], {}).get("modified", 0) for c in changes):
                    return self.send(dict(error="conflict"), 409)
                SHARD_STEPS.append((group, changes))
                revision = len(SHARD_STEPS)
                for c in changes:
                    k = c["key"]
                    assert k.startswith("shards/")
                    if c["op"] == "put":
                        store[k] = dict(key=k, modified=revision, value=c["value"])
                    elif c["op"] == "delete":
                        store.pop(k, None)
                if SHARD_LOSS and SHARD_LOSS[0] == revision:
                    SHARD_LOSS.clear()
                    self.close_connection = True
                    return
            self.send(dict(matched=True, revision=revision, changed=len(changes)))
        elif p == "rdb" and m in ("get", "scan") and body["name"] in SHARD_IDS:
            store = PARTITIONS[body["name"]]
            assert SHARD_IDS[body["name"]] == body["group_id"]
            rows = [store[k] for k in sorted(store) if
                    (k == body["key"] if m == "get" else k.startswith(body.get("prefix", "")) and k > body.get("after", ""))]
            self.send(dict(entries=rows, revision=len(SHARD_STEPS), more=False))
        elif p == "rdb" and m in ("get", "scan", "checkpoint"):
            assert body["group_id"] == CONTROL and n.name in DB_MEMBERS
            if m == "checkpoint":
                key = "operations/" + str(body["operation"])
                if "controller_epoch" in body:
                    assert LEASE["epoch"] == body["controller_epoch"]
                if "observer_epoch" in body:
                    assert LEASE["name"] == "nosctl-observer" and LEASE["epoch"] == body["observer_epoch"]
                if body["expected"] != JOURNAL.get(key, {}).get("modified", 0):
                    return self.send(dict(error="conflict"), 409)
                if key in JOURNAL:
                    old = json.loads(JOURNAL[key]["value"])
                    if old["plan"]["kind"] == "bundle":
                        next_record = json.loads(body["value"])
                        assert "complete" not in old and all(next_record[k] == v for k, v in old.items())
                CHECKPOINTS.append(body["value"])
                JOURNAL[key] = dict(key=key, modified=len(CHECKPOINTS), value=body["value"])
                self.send(dict(revision=len(CHECKPOINTS), matched=True, changed=1))
            else:
                rows = [JOURNAL[k] for k in sorted(JOURNAL) if
                        (k == body["key"] if m == "get" else k.startswith(body.get("prefix", "")) and k > body.get("after", ""))]
                self.send(dict(entries=rows[:2], revision=len(CHECKPOINTS), more=len(rows) > 2))
        elif (p, m) == ("cluster", "maintenance"):
            victim = NODES[body["host"]]
            WRITES.append((n.name, p, m, body))
            victim.maintenance = body["on"]
            if getattr(victim, "lost_maintenance", False):
                victim.lost_maintenance = False
                self.close_connection = True
                return
            self.send(dict(host=victim.name, maintenance=body["on"]))
        elif (p, m) == ("cluster", "drain"):
            WRITES.append((n.name, p, m, body))
            victim = NODES[body["host"]]
            assert victim.index == body["node"] and victim.ipc == body["key"] and body["cluster_id"] == CLUSTER
            if body["retire"]:
                assert victim.ticket == victim.seal == body["ticket"] and not victim.vms
                assert all(victim.name in g["removed"] for g in GROUPS.values())
                victim.member = False
                RETIRED.append(dict(host=victim.name, node=victim.index))
                if getattr(n, "lost_final", False):
                    n.lost_final = False
                    self.close_connection = True
                    return
            else:
                victim.ticket, victim.maintenance = body["ticket"], True
            self.send(dict(node=victim.index))
        elif (p, m) == ("vm", "host"):
            self.send(dict(drain_ticket=n.seal, pending=0, owned_nbs_roots=True, vnet_active=True, instance=n.index, hosts_digest=5,
                           revision=0 if n.stale else table_revision()))
        elif (p, m) == ("vm", "drain"):
            WRITES.append((n.name, p, m, body))
            n.seal = body["ticket"]
            if getattr(n, "lost_seal", False):
                n.lost_seal = False
                self.close_connection = True
                return
            self.send(body)
        elif (p, m) == ("vm", "migrate_check"):
            if body["name"] == "second":
                return self.send(dict(network=False, volumes=["extra"]))
            self.send(dict(network=True, volumes=["root"]))
        elif (p, m) == ("vm", "migrate"):
            WRITES.append((n.name, p, m, body))
            dest = NODES[body["host"]]
            dest.vms.append(n.vms.pop())
            VOLUMES[0].update(writer=dest.name, generation=4)
            PORT.update(node=dest.index, generation=PORT["generation"] + 1)
            self.send(dict(id=42), 202)
        elif (p, m) == ("vm", "image"):
            WRITES.append((n.name, p, m, body))
            VOLUMES.append(dict(name=body["name"], volume=8, kind="image", health="ok", readers=[], size=4096))
            self.send(dict(id=43), 202)
        elif p in GROUPS and m == "inventory":
            g = GROUPS[p]
            if n.name in g.get("no_inventory", []):
                return self.send(dict(error="no inventory"), 503)
            split = g.get("split")
            gid = FABRIC if p == "vnet" else STORAGE
            self.send(dict(confirmed=True, applied=32, stable=True, group_id="ee" * 16 if n.name == split else gid,
                           member=n.index+10, holds=g["holds"],
                           networks=NETWORKS, revision=table_revision(), instance=n.index, hosts_digest=5,
                           storage=[], gateways=[], ports=[dict(PORT, firewall_id=BINDING["firewall_id"])], hosts=[
                               dict(host=x.name, member=x.index + 10, vote="voter", leader=x.name == g.get("leader", "a"))
                               for x in NODES.values() if x.member and x.name not in g["removed"]
                               and (x.name == split) == (n.name == split)]))
        elif p in GROUPS and m == "drain":
            WRITES.append((n.name, p, m, body))
            g = GROUPS[p]
            if body["retire"]:
                assert body["host"] not in g["removed"]
                g["removed"].add(body["host"])
                if n.drop_retire:
                    n.drop_retire = False
                    self.close_connection = True
                    return
            else:
                assert not g["holds"]
                g["holds"].append(dict(**body, evacuated=True))
            self.send(body)
        elif p == "nbs" and m in ("device_check", "device_register"):
            assert body == dict(device="part:work", group_id=STORAGE, member=n.index + 10)
            if m == "device_register":
                assert not getattr(n, "registered", False)
                n.registered = True
                WRITES.append((n.name, p, m, body))
                self.close_connection = True
                return
            self.send(dict(id=body["device"], group_id=STORAGE, member=body["member"],
                           size=16 << 20, device=1 if getattr(n, "registered", False) else None))
        elif (p, m) == ("nbs", "volume_state"):
            assert body == {"name": "work"}
            self.send(dict(DISK, name="work", confirmed=True, group_id=STORAGE, leader=n.name == "a"))
        elif (p, m) == ("nbs", "volume_apply"):
            assert body["group_id"] == STORAGE and body["name"] == "work"
            VOLUME_WRITES.append(body)
            if body["expected_mib"] == 0:
                assert DISK["volume"] is None and DISK["next_volume"] == body["volume"]
                assert body["host"] == "c" and body["member"] == 13
                DISK.update(next_volume=body["volume"] + 1, create_id=body["create_id"],
                            volume=dict(name="work", kind="volume", volume=body["volume"], health="ok", writer=None,
                                        host=body["host"], generation=0, readers=[], size=body["size_mib"] << 20))
            else:
                disk = DISK["volume"]
                assert body["volume"] == disk["volume"] and body["expected_mib"] == disk["size"] >> 20
                assert body["generation"] == disk["generation"]
                disk.update(size=body["size_mib"] << 20, health="degraded")
            if getattr(n, "lose_volume", False):
                self.close_connection = True
                return
            self.send(dict(volume=body["volume"]))
        elif (p, m) == ("nbs", "volumes"):
            assert body["confirmed"]
            page = [v for v in VOLUMES if v["volume"] >= body["from"]]
            self.send(dict(volumes=page[:1], next=page[1]["volume"] if len(page) > 1 else None))
        elif (p, m) == ("nbs", "volume"):
            assert body["confirmed"]
            self.send(next(v for v in VOLUMES if v["name"] == body["name"]))
        elif (p, m) == ("nbs", "image_delete"):
            assert body == dict(group_id=STORAGE, name="base", volume=8)
            WRITES.append((n.name, p, m, body))
            VOLUMES.pop()
            self.send(body)
        elif (p, m) == ("fw", "inspect"):
            assert n.name == "b" and body["name"] == "edge"
            self.send(n.local_policy)
        elif (p, m) == ("fw", "replace"):
            assert n.name == "b" and body["name"] == "edge"
            assert body["file_sha256"] == n.local_policy["file_sha256"]
            assert body["rule_count"] == len(body["rules"])
            WRITES.append((n.name, p, m, body))
            written = n.local_policy["rules"] != body["rules"]
            if written:
                n.local_policy.update(rules=body["rules"], file_sha256="27" * 32, installed=False)
                # The file made it to disk but the worker lost the reply
                # before the switch picked up the replacement.
                self.close_connection = True
                return
            n.local_policy["installed"] = True
            self.send(dict(written=False, cut=2))
        elif (p, m) == ("vnet", "port_state"):
            assert body["port"] == PORT["id"]
            answer = dict(BINDING, port=PORT["id"], node=PORT["node"], uuid=PORT["vm"],
                          generation=PORT["generation"], group_id=FABRIC, confirmed=True,
                          revision=table_revision(), nic=0, vni=PORT["vni"])
            if "public_ip" in body:
                assert body["public_ip"] == "198.51.100.55"
                answer["candidate_gateway"] = 2
            self.send(answer)
        elif (p, m) == ("vnet", "port_apply"):
            assert body["port"] == PORT["id"] and body["generation"] == PORT["generation"]
            assert body["uuid"] == PORT["vm"] and body["group_id"] == FABRIC
            assert body["revision"] == table_revision()
            PORT_WRITES.append(body)
            BINDING.update({k: body[k] for k in ("firewall_id", "public_ip", "gateway") if k in body})
            if getattr(n, "lose_port", False):
                self.close_connection = True
                return
            self.send(dict(port=body["port"], revision=table_revision()))
        elif (p, m) == ("vnet", "firewall"):
            assert body == dict(name="edge", confirmed=True)
            rules = [dict(n=i+1, rule=s) for i, s in enumerate(POLICY["rules"])]
            self.send(dict(POLICY, rules=rules, confirmed=True, group_id=FABRIC,
                           table_revision=table_revision()))
        elif (p, m) == ("vnet", "firewall_apply"):
            assert body["id"] == POLICY["id"] and body["revision"] == POLICY["revision"]
            assert body["rule_count"] == len(body["rules"]) and body["group_id"] == FABRIC
            assert body["table_revision"] == table_revision()
            POLICY_WRITES.append(body)
            POLICY.update({k: body[k] for k in ("in", "out", "rules")})
            POLICY["revision"] += 1
            if getattr(n, "lose_policy", False):
                self.close_connection = True
                return
            self.send(dict(id=POLICY["id"], revision=POLICY["revision"]))
        elif (p, m) == ("vnet", "reconcile"):
            assert body["vni"] == 0 and not NETWORKS
            WRITES.append((n.name, p, m, body))
            NETWORKS.append(dict(body, vni=11, encrypt=True, version=9, generation=9))
            self.send(dict(vni=11))
        elif (p, m) == ("system", "info"):
            self.send(dict(boot_id=n.boot, cpus=4, log_level=n.level))
        elif (p, m) == ("system", "set_log_level"):
            if getattr(n, "block_settings", False):
                return self.send(dict(error="operator changed the setting"), 409)
            assert body["expected"] == n.level and body["boot_id"] == n.boot
            n.level = body["level"]
            WRITES.append((n.name, p, m, body))
            self.send(dict(log_level=n.level))
        elif (p, m) == ("vm", "forwards"):
            if getattr(n, "lost_forwards", False):
                return self.send(dict(error="forward table unavailable"), 503)
            self.send(dict(forwards=getattr(n, "relays", [])))
        elif (p, m) == ("vnet", "ports"):
            self.send(dict(ports=getattr(n, "bindings", [])))
        elif (p, m) == ("vm", "cpu_models"):
            self.send(dict(models=[dict(name="host", available=True)]))
        elif (p, m) == ("system", "memory"):
            self.send(dict(total_bytes=1 << 30))
        elif (p, m) == ("control", "schedule"):
            assert set(body) == {"group_id", "cpus", "memory_mib", "policy"} and body["group_id"] == CONTROL
            eligible = [x for x in NODES.values() if x.member and not x.maintenance]
            rows = []
            for x in eligible:
                held = JOURNAL.get("capacity/" + x.name, {})
                data = dict(node=x.index, cpus=8, available_cpus=x.room, assigned_vcpus=8-x.room,
                            required_cpus=body["cpus"], required_bytes=body["memory_mib"] << 20,
                            free_bytes=x.ram << 20, memory_bytes=8192 << 20, vms_listed=1, vms_max=32,
                            resident_mib=getattr(x, "resident", 0), resident_cpus=0)
                rows.append(dict(host=x.name, capacity=data, capacity_revision=held.get("modified", 0)))
            self.send(dict(cluster_id=n.cluster, group_id=CONTROL, probed=len(eligible),
                           unanswered=int(getattr(n, "incomplete", False)), candidates=rows))
        elif (p, m) == ("vm", "capacity"):
            PROBES.append((n.name, body))
            if body.get("cpu_model") == "IceLake-Server" and n.name != "c":
                return self.send(dict(error="unsupported CPU"), 409)
            if not n.compute:
                self.send(dict(error="not a compute node"), 404)
                return
            fit = dict(cpus=8, available_cpus=n.room, assigned_vcpus=8-n.room, required_cpus=body.get("cpus", 1),
                       free_bytes=n.ram << 20, memory_bytes=8192 << 20, required_bytes=body.get("memory_mib", 1024) << 20,
                       vms_listed=1, vms_max=32)
            if body.get("budget_group") == CONTROL:
                fit["resident_mib"] = getattr(n, "resident", 0)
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
            if body["name"] == "ha":
                return self.send(dict(vm=next(v for v in n.vms if v["name"] == "ha"), config_sha256="ab" * 32,
                                      control_group=CONTROL, config=dict(has_pci=False), disks=[dict(path="nbs:root", read_only=False)]))
            row = next(v for v in n.vms if v["name"] == body["name"])
            if "resources/vm/" + body["name"] in JOURNAL:
                return self.send(dict(vm=row, control_group=CONTROL, config_sha256="ab" * 32))
            self.send(dict(vm=dict(row, uuid="replaced") if getattr(n, "replace_uuid", False) else row))
        elif (p, m) == ("cluster", "invite"):
            WRITES.append((n.name, p, m, body))
            if getattr(n, "lose_invitation", False):
                n.invitations = [dict(id="18446744073709551614", host=body["host"])]
                self.close_connection = True
                return
            self.send(dict(id="18446744073709551614", token="opaque"))
        elif (p, m) == ("cluster", "join"):
            assert body == {"token": "opaque"}
            n.member = True
            WRITES.append((n.name, p, m, {}))
            if getattr(n, "lose_join", False):
                self.close_connection = True
                return
            self.send(dict(id=23), 202)
        elif p in ("nbs", "vnet") and m == "status":
            g = GROUPS[p]
            self.send(dict(member=n.name not in g["removed"], node=n.index+10, source=n.name,
                           stopped="stopped" if n.name in g.get("stopped", []) else None))
        elif p in GROUPS and m in ("cs", "networks", "hosts", "devices"):
            if n.name in GROUPS[p].get("unavailable", []):
                return self.send(dict(error="offline"), 503)
            self.send(dict(source=n.name, devices=[dict(id="part:example", host="b")]))
        else:
            WRITES.append((n.name, p, m, body))
            if n.drop:
                self.close_connection = True
            elif route == "jobs":
                self.send(dict(id="18446744073709551615"), 202)
            else:
                self.send(body)


class Server(ThreadingHTTPServer):
    busy = 0
    hold = None

    def get_request(self):
        conn, peer = super().get_request()
        if self.hold is not None:
            gate, self.hold = self.hold, None
            if not gate.wait(8):
                self.expired = True
            conn.close()
            raise ConnectionResetError()
        if self.busy:
            self.busy -= 1
            conn.settimeout(3)
            conn.recv(1)  # Ensure TCP has connected and ClientHello is in flight.
            conn.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            conn.close()
            raise ConnectionResetError()
        return self.tls.wrap_socket(conn, server_side=True), peer


def start(dirpath, name, index):
    wire.keygen(name, dirpath)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.minimum_version = ssl.TLSVersion.TLSv1_3
    tls.load_cert_chain(dirpath / (name + ".crt"), dirpath / (name + ".key"))
    tls.load_verify_locations(cafile=dirpath / "operator.crt")
    tls.verify_mode = ssl.CERT_REQUIRED
    s = Server(("127.0.0.1", 0), Handler)
    s.tls = tls
    s.pin = wire.fingerprint(wire.pem_cert(dirpath / (name + ".crt")))
    s.ipc = ("%02x" % index) * 32
    s.cluster, s.name, s.index = CLUSTER, name, index
    s.identity, s.boot = "host-" + name, "boot-" + name
    s.role, s.requests, s.member, s.quorum = "admin", 0, index != 3, True
    s.level = s.version = 1
    s.ticket = s.seal = 0
    s.control = CONTROL
    s.drop_retire = s.stale = False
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


def power_checks(d, b, c, second):
    # A missing management endpoint alone never moves a guest. Treat an
    # adapter response from a different host incarnation as no proof.
    vmid = "14000000-0000-4000-8000-0123456789ab"
    spec = dict(name="ha", cluster=CLUSTER, host="c", node=c.index, standby="b", standby_id=b.index,
                restart="anywhere", uuid=vmid)
    JOURNAL["resources/vm/ha"] = dict(key="resources/vm/ha", created=10, modified=10, value=json.dumps(spec))
    JOURNAL["desired/ha"] = dict(key="desired/ha", created=10, modified=10, value="running")
    for suffix in [[], ["--dry-run"]]:
        cli("vm", "desired", "ha", "running", "--node", "b", *suffix, code=2)
        cli("vm", "unmanage", "ha", "--node", "b", "--confirm", "ha", *suffix, code=2)
    b.vms.append(dict(name="ha", uuid=vmid, state="off", folder=True, protected=False))
    c.api_down = True
    args = ["controller", "run", "--once"]
    assert json.loads(cli(*args, "--operations-only", env=second))["placements_checked"] == 0
    cli(*args, "--operations-only", "--fence-agent", "/bin/false", code=2)
    cli(*args, code=2, env=second)
    agent = d / "fence.py"
    source = """#!/usr/bin/env python3
import json, sys
assert sys.argv[1:] == ['verify-off']
q = json.load(sys.stdin)
assert q['host'] == 'c' and q['node'] == 3 and q['uuid'] == '%s'
if False:
    q['nonce'] += 1
print(json.dumps(dict(challenge=q, powered_off=True, held=True, receipt='independent-power-off')))
""" % vmid
    agent.write_text(source.replace("if False:", "if True:"))
    agent.chmod(0o700)
    cli(*args, "--fence-agent", agent, code=2, env=second)
    assert JOURNAL["desired/ha"]["value"] == "running" and not WRITES
    agent.write_text(source.replace("if False:", "if q['revision'] > 10:"))
    result = subprocess.run([BIN, *args, "--fence-agent", agent], env=second, timeout=15, capture_output=True, text=True)
    assert result.returncode == 2 and JOURNAL["desired/ha"]["value"] == "fencing" and not WRITES, (
        JOURNAL["desired/ha"], result.stdout, result.stderr)
    agent.write_text(source)
    cli(*args, "--fence-agent", agent, env=second)
    assert JOURNAL["desired/ha"]["value"] == "standby-running" and not WRITES
    b.slow_job = True
    RENEWALS.clear()
    result = subprocess.run([BIN, *args, "--timeout", "30"], env=second, timeout=40, capture_output=True, text=True)
    assert result.returncode == 0 and RENEWALS and not b.slow_job, (result.stderr, RENEWALS)
    cli(*args, env=second)
    assert [(h, p, m) for h, p, m, _ in WRITES] == [("b", "vmctl", "power")]
    c.api_down = False
    b.vms.pop()
    WRITES.clear()
    spec.update(nbs=STORAGE, volumes=[dict(name="root", volume=1)], config_sha256="ab"*32)
    JOURNAL["resources/vm/ha"]["value"] = json.dumps(spec)
    JOURNAL["desired/ha"].update(modified=32, value="stopped")
    for x in (b, c):
        x.vms.append(dict(name="ha", uuid=vmid, state="off", folder=True, protected=False, cpus=1, memory_mib=128))
    move = ["vm", "relocate", "ha", "--to", "b", "--start"]
    cli(*move, "--dry-run", code=2)  # outstanding NBS writer
    VOLUMES[0]["writer"] = None
    assert json.loads(cli(*move, "--dry-run"))["expected"] == 32 and not WRITES
    assert json.loads(cli(*move, "--confirm", "ha"))["owner"] == "b"
    assert json.loads(cli(*move, "--confirm", "ha"))["replay"]
    assert [w[2] for w in WRITES] == ["quiesce", "quiesce", "placement"]
    WRITES.clear()
    manifest = d / "managed.toml"
    text = ('apiVersion = "nos/v1alpha1"\nkind = "ManagedVM"\n[metadata]\nname = "ha"\n'
            'uuid = "' + vmid + '"\n[spec]\npower = "stopped"\n')
    for invalid in [text.replace(vmid, "different"), text + "mtu = 1400\n", text.replace("stopped", "reboot")]:
        manifest.write_text(invalid)
        cli("apply", "-f", manifest, code=2)
    manifest.write_text(text)
    cli("diff", "-f", manifest, "--exit-code", code=5)
    assert not json.loads(cli("apply", "-f", manifest, "--dry-run"))["applied"] and not WRITES
    applied = json.loads(cli("apply", "-f", manifest, "--wait"))
    assert applied["ready"] and applied["owner"] == "b" and JOURNAL["desired/ha"]["value"] == "standby-stopped"
    assert not json.loads(cli("apply", "-f", manifest))["change"]
    cli("diff", "-f", manifest, "--exit-code")
    assert json.loads(cli("status", "vm", "ha"))["observed"] == "off"
    assert json.loads(cli("wait", "vm", "ha", "--for", "ready"))["ready"]
    assert len(WRITES) == 1 and WRITES[0][3]["expected"] == 33
    VOLUMES[0]["writer"] = "c"
    for x in (b, c):
        x.vms.pop()
    del JOURNAL["relocations/ha"]
    del JOURNAL["resources/vm/ha"], JOURNAL["desired/ha"]
    WRITES.clear()


def shard_checks(d, second):
    # Lose the client after every durable phase in turn, including after
    # one participant publishes. No read can escape a non-idle revision.
    shard = ["db", "shard"]
    cli(*shard, "create", "bank", "--shards", "east@a,west@b")
    file = d / "transfer.json"
    keys = [next("account%d" % k for k in range(128)
                 if hashlib.sha256(("account%d" % k).encode()).digest()[7] % 2 == i) for i in range(2)]
    def txn(token, code=0):
        return cli(*shard, "txn", "bank", "-f", file, "--id", token, code=code)
    file.write_text(json.dumps([dict(op="put", key=k, value="50", expected=0) for k in keys]))
    assert json.loads(txn("seed"))["committed"]
    file.write_text(json.dumps([dict(op="add", key=k, delta=delta, min=0, max=100)
                                for k, delta in zip(keys, [-1, 1])]))
    for step in range(1, 8):
        token = "tx%d" % step
        SHARD_LOSS.append(len(SHARD_STEPS) + step)
        txn(token, code=4)
        assert not SHARD_LOSS
        if step != 7:
            cli(*shard, "scan", "bank", code=2)
            if step == 5:
                cli("controller", "run", "--once", env=second)
            else:
                cli(*shard, "recover", "bank", env=second)
        result = json.loads(txn(token))
        assert result["replayed"] and result["committed"]
        rows = json.loads(cli(*shard, "get", "bank", *keys))["entries"]
        assert {e["key"]: int(e["value"]) for e in rows} == dict(zip(keys, [50-step, 50+step]))
    file.write_text(json.dumps([dict(op="delete", key=k) for k in keys]))
    txn("tx7", code=2)
    assert not any("/prepared/" in k for store in PARTITIONS.values() for k in store)
    print("distributed transaction recovered after all seven writes", flush=True)

    # Make four independent clients read the exact same idle revision,
    # then submit different transfers against the same observed balances.
    versions = {r["key"]: r["modified"] for r in rows}
    file.write_text(json.dumps([dict(op="add", key=k, delta=delta, min=0, max=100, expected=versions[k])
                                for k, delta in zip(keys, [-3, 3])]))
    tokens = ["race%d" % i for i in range(4)]
    revision = JOURNAL["shards/maps/bank"]["modified"]
    SHARD_RACE[revision] = threading.Barrier(len(tokens), timeout=10)
    def race(token):
        return subprocess.run([BIN, *shard, "txn", "bank", "-f", file, "--id", token],
                              env=second if token in tokens[::2] else ENV,
                              timeout=20, capture_output=True, text=True)
    with ThreadPoolExecutor(max_workers=len(tokens)) as pool:
        results = list(pool.map(race, tokens))
    del SHARD_RACE[revision]
    winners = [json.loads(r.stdout)["id"] for r in results if r.returncode == 0]
    assert len(winners) == 1, results
    assert all(r.returncode == 0 or "conflict" in r.stderr for r in results), results
    for token in tokens:
        result = json.loads(txn(token))
        assert result["committed"] == result["replayed"] == (token in winners), result
    rows = json.loads(cli(*shard, "scan", "bank"))["entries"]
    assert {e["key"]: int(e["value"]) for e in rows} == dict(zip(keys, [40, 60]))
    assert not any("/prepared/" in k for store in PARTITIONS.values() for k in store)
    print("one of four concurrent two-group transfers committed", flush=True)


    # Exercise all seven durable transitions across the JSON precision
    # boundary. The last debit also reaches the signed minimum.
    balances = [40, 60]
    deltas = [2**53-1, -(2**53-1), 2**53, -(2**53), 2**63-1, -(2**63), 2**53]
    for step, delta in enumerate(deltas, 1):
        token = "wide%d" % step
        file.write_text(json.dumps([dict(op="add", key=k, delta=delta, min=0, max=2**64-1) for k in keys]))
        SHARD_LOSS.append(len(SHARD_STEPS) + step)
        txn(token, code=4)
        assert not SHARD_LOSS
        if step == 1:
            # Replace every original east replica while P is pending.
            NODES["a"].moved = NODES["b"].moved = True
            bad = "shards/maps/alpha"
            JOURNAL[bad] = dict(key=bad, modified=1, value="{}")
            report = json.loads(cli("controller", "run", "--once", code=2, env=second))
            assert report["shard_errors"] == report["shards_recovered"] == 1
            del JOURNAL[bad]
        else:
            cli(*shard, "recover", "bank", env=second)
        replay = json.loads(txn(token))
        assert replay["committed"] and replay["replayed"]
        balances = [x + delta for x in balances]
        rows = json.loads(cli(*shard, "scan", "bank"))["entries"]
        assert {e["key"]: int(e["value"]) for e in rows} == dict(zip(keys, balances))
    NODES["a"].moved = NODES["b"].moved = False
    before = len(SHARD_STEPS)
    cli(*shard, "compact", "bank", "--epoch", "0", "--dry-run")
    assert len(SHARD_STEPS) == before
    for _ in range(2):
        cleanup = json.loads(cli(*shard, "compact", "bank", "--epoch", "0", "--confirm", "bank"))
        assert cleanup["epoch"] == 1 and not cleanup["pruning"]
    assert not any(key.startswith("shards/results/bank/") for key in JOURNAL)
    txn("wide7", code=2)
    assert json.loads(cli(*shard, "scan", "bank"))["entries"] == rows
    file.write_text(json.dumps([dict(op="add", key=keys[0], delta=1, min=0, max=2**64-1)]))
    for replay in (False, True):
        reply = json.loads(cli(*shard, "txn", "bank", "-f", file, "--id", "fresh", "--epoch", "1"))
        assert reply["committed"] and reply["replayed"] == replay
    print("wide deltas, replacement member and independent recovery", flush=True)


def volume_checks(d, b):
    file = d / "volume.toml"
    header = ('apiVersion = "nos/v1alpha1"\nkind = "NBSVolume"\n[metadata]\nname = "work"\n'
              'id = 9\ngroup_id = "' + STORAGE + '"\n')
    create = (header + 'expected_mib = 0\ncreate_id = "' + "11" * 16 +
              '"\n[spec]\nsize_mib = 8\npreferred_host = "c"\n')
    grow = header + 'expected_mib = 8\ngeneration = 4\n[spec]\nsize_mib = 16\n'
    cmd = ["apply", "-f", file, "--via", "b"]
    status = ["status", "nbsvolume", "work", "--via", "b"]
    before = json.loads(cli(*status))
    assert before["next_volume"] == 9 and before["volume"] is None and not before["ready"]
    for bad in [create.replace("id = 9", "id = 10"), create.replace("11" * 16, "00" * 16),
                create.replace(STORAGE, "ff" * 16), create.replace("NBSVolume", "VNetPort"),
                create + 'guest_port = 80\n', grow.replace("16\n", "4\n"), grow]:
        file.write_text(bad)
        cli(*cmd, code=2)
    file.write_text(create)
    assert json.loads(cli(*cmd, "--dry-run"))["action"] == "create" and not VOLUME_WRITES
    b.lose_volume = True
    cli(*cmd, code=4)
    b.lose_volume = False
    operation = str(json.loads(CHECKPOINTS[-1])["id"])
    own = DISK.pop("create_id")
    cli("operation", "resume", operation, code=2)  # A regular disk has no receipt.
    DISK["create_id"] = "33" * 16
    cli(*cmd, code=2)
    DISK["create_id"] = own
    assert json.loads(cli("operation", "resume", operation, "--wait"))["committed_mib"] == 8
    assert json.loads(cli("diff", "-f", file, "--exit-code"))["action"] == "unchanged"
    assert len(VOLUME_WRITES) == 1
    disk = DISK["volume"]
    disk.update(generation=4, writer="a")
    for bad in [grow.replace("generation = 4", "generation = 2"), grow.replace("mib = 8", "mib = 6")]:
        file.write_text(bad)
        cli(*cmd, code=2)
    file.write_text(grow)
    assert json.loads(cli("diff", "-f", file, "--exit-code", code=5))["check_guest_size"]
    cli(*cmd, "--timeout", "2", "--wait", code=4)
    assert not json.loads(cli(*status))["ready"]
    assert json.loads(cli("controller", "run", "--once"))["pending"] == 1
    disk["health"] = "ok"
    assert json.loads(cli("controller", "run", "--once"))["completed"] == 1
    again = json.loads(cli(*cmd, "--wait"))
    assert again["ready"] and again["committed_mib"] == 16 and again["check_guest_size"]
    assert json.loads(cli("wait", "nbsvolume", "work", "--for", "ready"))["volume"]["generation"] == 4
    disk["kind"] = "image"
    cli("wait", "nbsvolume", "work", "--for", "ready", code=2)
    cli(*cmd, code=2)
    disk["kind"] = "volume"
    disk["volume"] += 1
    cli(*cmd, code=2)
    DISK["volume"] = None
    file.write_text(create)
    cli(*cmd, code=2)
    assert len(VOLUME_WRITES) == 2

    folder = d / "disks"
    folder.mkdir()
    (folder / "work.toml").write_text(create.replace("id = 9", "id = 10").replace("11" * 16, "22" * 16))
    b.lose_volume = True
    failed = json.loads(cli("apply", "-f", folder, "--via", "b", code=4))
    b.lose_volume = False
    parent = str(failed["operation"])
    child = str(json.loads(cli("operation", "get", parent))["plan"]["children"][0])
    started = json.loads(cli("operation", "get", child))
    assert started["plan"]["bundle_id"] == int(parent) and "complete" not in started
    done = json.loads(cli("operation", "resume", parent, "-f", folder))
    assert done["complete"] and done["items"][0]["state"] == "applied"
    receipt = json.loads(cli("operation", "get", child))
    assert receipt["complete"] and receipt["accepted"] == 10 and len(VOLUME_WRITES) == 3


def admission_checks():
    assert not WRITES
    n = NODES["d"]
    n.lose_join, n.quorum = True, False
    cli("node", "join", "d", "--via", "a", code=4)
    record = json.loads(CHECKPOINTS[-1])
    assert record["plan"]["kind"] == "join" and record["job-join"] is None
    assert record["invitation"] == "18446744073709551614"
    assert all("opaque" not in x for x in CHECKPOINTS)
    cli("operation", "resume", str(record["id"]), "--via", "d", code=2)
    resume = ["operation", "resume", str(record["id"]), "--via", "b"]
    cli(*resume, code=4)  # One side has admitted the host, the other cannot yet confirm.
    n.lose_join, n.quorum = False, True
    key, n.ipc = n.ipc, "cc" * 32
    cli(*resume, code=2)
    n.ipc, n.vote, n.boot = key, "joining", "new-boot"
    assert json.loads(cli("controller", "run", "--once"))["pending"] == 1
    n.vote, n.applied = "learner", 2
    assert json.loads(cli("controller", "run", "--once"))["pending"] == 1
    n.applied = 3
    assert json.loads(cli("controller", "run", "--once"))["completed"] == 1
    assert json.loads(CHECKPOINTS[-1])["admitted"] == n.index
    assert json.loads(cli(*resume, "--wait"))["vote"] == "learner"
    assert [w[2] for w in WRITES] == ["invite", "join"]
    n.member = False
    WRITES.clear()


def port_checks(d, a, b):
    file = d / "port.toml"
    header = ('apiVersion = "nos/v1alpha1"\nkind = "VNetPort"\n[metadata]\nname = "29"\n'
              'uuid = "uuid-c"\ngeneration = 4\ngroup_id = "' + FABRIC + '"\nrevision = %d\n[spec]\n')
    rev = table_revision()
    address = 'public_ip = "198.51.100.55"\ngateway = 2\n'
    cmd = ["apply", "-f", file, "--via", "a"]
    valid = header % rev + address
    for bad in [header % rev, valid.replace("29", "029"), valid.replace("uuid-c", "uuid-a"),
                valid.replace("gateway = 2", "gateway = 1"), valid.replace("gateway = 2", ""),
                valid.replace("100.55", "256.55"), valid + "guest_port = 80\n", header % (rev + 1) + address,
                valid.replace("generation = 4", "generation = 2"), valid.replace("VNetPort", "TCPForward")]:
        file.write_text(bad)
        cli(*cmd, code=2)
    file.write_text(valid)
    b.maintenance = True
    cli(*cmd, code=2)
    b.maintenance = False
    assert json.loads(cli(*cmd, "--dry-run"))["change"] and not PORT_WRITES
    a.lose_port = True
    cli(*cmd, code=4)
    a.lose_port = False
    operation = str(json.loads(CHECKPOINTS[-1])["id"])
    assert len(PORT_WRITES) == 1
    assert json.loads(cli("operation", "resume", operation, "--wait"))["ready"]
    assert json.loads(cli(*cmd))["binding"]["firewall_id"] == 7
    assert not json.loads(cli("diff", "-f", file, "--exit-code"))["change"]
    file.write_text(header % rev + "firewall_id = 8\n")
    cli(*cmd, code=2)
    file.write_text(header % (rev + 1) + "firewall_id = 8\n")
    b.stale = True
    cli(*cmd, "--wait", "--timeout", "2", code=4)
    assert not json.loads(cli("status", "vnetport", "29"))["ready"]
    assert json.loads(cli("controller", "run", "--once"))["pending"] == 1
    b.stale = False
    assert json.loads(cli("controller", "run", "--once"))["completed"] == 1
    result = json.loads(cli("wait", "vnetport", "29", "--for", "ready"))
    assert result["binding"]["public_ip"] == "198.51.100.55" and result["binding"]["firewall_id"] == 8
    # Moving away and back invalidates even a manifest with matching values.
    PORT["generation"] += 2
    cli(*cmd, code=2)
    cli("operation", "resume", operation, "--wait", code=2)
    assert len(PORT_WRITES) == 2

    # The policy advances the shared table but its reply never reaches
    # the parent. Recover its exact revision before changing the port.
    folder = d / "bindings"
    folder.mkdir()
    (folder / "a.toml").write_text((header % table_revision()).replace("generation = 4", "generation = 6") +
                                   "firewall_id = 7\n")
    (folder / "z.toml").write_text(
        'apiVersion = "nos/v1alpha1"\nkind = "VNetFirewall"\n[metadata]\nname = "edge"\n'
        'id = 7\ngroup_id = "' + FABRIC + '"\nrevision = 3\n[spec]\ninbound = "deny"\noutbound = "allow"\n'
        'rules = ["deny in tcp 22"]\n')
    a.lose_policy = True
    failed = json.loads(cli("apply", "-f", folder, "--via", "a", code=4))
    a.lose_policy = False
    assert [s["state"] for s in failed["items"]] == ["blocked", "failed"]
    assert len(POLICY_WRITES) == 3 and len(PORT_WRITES) == 2
    resumed = json.loads(cli("operation", "resume", str(failed["operation"]), "-f", folder))
    assert resumed["complete"] and all(s["table_change"] for s in resumed["items"])
    assert len(POLICY_WRITES) == 3 and len(PORT_WRITES) == 3 and BINDING["firewall_id"] == 7


def policy_checks(d, a, b):
    file = d / "edge.toml"
    header = ('apiVersion = "nos/v1alpha1"\nkind = "VNetFirewall"\n[metadata]\nname = "edge"\n'
              'id = 7\ngroup_id = "' + FABRIC + '"\nrevision = 1\n[spec]\ninbound = "deny"\noutbound = "allow"\n')
    rules = 'rules = ["deny in tcp 22", "allow in tcp 22,443"]\n'
    cmd = ["apply", "-f", file, "--via", "a"]
    for bad in [header, header + 'rules = ["bad rule"]', (header + rules).replace("id = 7", "id = 9"),
                (header + rules).replace(FABRIC, "ff" * 16)]:
        file.write_text(bad)
        cli(*cmd, code=2)
    file.write_text(header + rules)
    preview = json.loads(cli("diff", "-f", file, "--exit-code", code=5))
    assert preview["change"] and preview["ports"][0]["id"] == PORT["id"] and not POLICY_WRITES
    a.lose_policy = True
    cli(*cmd, code=4)
    a.lose_policy = False
    operation = str(json.loads(CHECKPOINTS[-1])["id"])
    assert len(POLICY_WRITES) == 1
    assert json.loads(cli("operation", "resume", operation, "--wait"))["ready"]
    cli(*cmd)
    cli("diff", "-f", file, "--exit-code")
    b.stale = True
    assert not json.loads(cli("status", "vnetfirewall", "edge"))["ready"]
    b.stale = False
    file.write_text(header + 'rules = []\n')
    cli(*cmd, code=2)  # A newer policy has already been accepted.
    file.write_text(header.replace("revision = 1", "revision = 2") + 'rules = []\n')
    assert json.loads(cli(*cmd, "--wait"))["firewall"]["rules"] == []
    assert len(POLICY_WRITES) == 2 and POLICY["revision"] == 3
    assert json.loads(cli("wait", "vnetfirewall", "edge", "--for", "ready"))["ready"]

    b.local_policy = {"name": "edge", "file_sha256": "18" * 32, "cached": True, "installed": True,
                      "in": "deny", "out": "allow", "ports": [3], "rules": []}
    header = ('apiVersion = "nos/v1alpha1"\nkind = "HostFirewall"\n[metadata]\nname = "edge"\n'
              'host = "b"\nhost_id = "' + b.identity + '"\nfile_sha256 = "' + b.local_policy["file_sha256"] +
              '"\n[spec]\ninbound = "deny"\noutbound = "allow"\n')
    for invalid in [header.replace(b.identity, "replacement"), header.replace("18" * 32, "99" * 32)]:
        file.write_text(invalid + rules)
        cli(*cmd, code=2)
    assert not WRITES
    file.write_text(header + rules)
    assert json.loads(cli("diff", "-f", file))["rewrite_file"]
    cli(*cmd, code=4)
    job = str(json.loads(CHECKPOINTS[-1])["id"])
    diff = json.loads(cli("apply", "-f", file, "--dry-run"))
    assert diff["repair_installation"] and not diff["rewrite_file"] and len(WRITES) == 1
    assert not json.loads(cli("status", "hostfirewall", "edge", "--node", "b"))["ready"]
    final = json.loads(cli("operation", "resume", job, "--wait"))
    assert final["ready"] and not final["effect"]["written"] and final["effect"]["cut"] == 2
    assert json.loads(cli(*cmd))["ready"]
    assert json.loads(cli("wait", "hostfirewall", "edge", "--node", "b", "--for", "ready"))["installed"]
    assert len(WRITES) == 2 and WRITES[1][3]["file_sha256"] == "27" * 32
    WRITES.clear()


def settings_checks(d, b):
    file = d / "settings.toml"
    content = ('apiVersion = "nos/v1alpha1"\nkind = "VMSettings"\n[metadata]\nname = "shared"\n'
               'uuid = "uuid-b"\nhost = "b"\nhost_id = "' + b.identity + '"\nconfig_sha256 = "' +
               "11"*32 + '"\n[spec]\ncpus = 2\n')
    b.file_version, b.vcpus, b.phase, b.active_cpus = "11"*32, 1, "running", 1
    cmd = ["apply", "-f", file]
    for bad in [content.replace("cpus = 2", "cpus = 0"), content.replace(b.identity, "replacement"),
                content.replace("11"*32, "33"*32), content + "port = 80\n", content.replace("VMSettings", "TCPForward")]:
        file.write_text(bad)
        cli(*cmd, code=2)
    file.write_text(content)
    assert json.loads(cli("diff", "-f", file, "--exit-code", code=5))["action"] == "RestartRequired"
    cli(*cmd, code=1)
    b.phase = "moving"
    assert json.loads(cli(*cmd, "--dry-run"))["blocked"]
    cli(*cmd, code=1)
    b.phase = "off"
    assert not WRITES
    cli(*cmd, code=4)
    op = str(json.loads(CHECKPOINTS[-1])["id"])
    b.file_version = "33"*32
    cli("operation", "resume", op, code=2)
    b.file_version = "22"*32
    assert json.loads(cli("operation", "resume", op))["ready"]
    assert not json.loads(cli("diff", "-f", file, "--exit-code"))["change"]
    b.phase = "running"
    row = json.loads(cli("status", "vmsettings", "shared", "--node", "b"))
    assert not row["ready"] and row["restart_required"]
    b.active_cpus = 2
    assert json.loads(cli("wait", "vmsettings", "shared", "--node", "b", "--for", "ready"))["ready"]
    assert len(WRITES) == 1 and WRITES.pop()[2] == "settings_apply"


def forward_checks(d, b):
    file = d / "forward.toml"
    content = ('apiVersion = "nos/v1alpha1"\nkind = "TCPForward"\n[metadata]\nname = "shared"\n'
               'uuid = "uuid-b"\nhost = "b"\nhost_id = "' + b.identity + '"\n[spec]\nport = 8080\nguest_port = 80\n')
    file.write_text(content.replace("uuid-b", "uuid-c"))
    cli("apply", "-f", file, code=1)  # API rejects a foreign UUID with HTTP 409.
    for bad in [content.replace("8080", "0"), content.replace(b.identity, "replacement"), content + 'power = "running"\n']:
        file.write_text(bad)
        cli("apply", "-f", file, code=2)
    assert not WRITES
    file.write_text(content)
    cli("diff", "-f", file, "--exit-code", code=5)
    cli("apply", "-f", file, code=4)
    op = str(json.loads(CHECKPOINTS[-1])["id"])
    assert json.loads(cli("operation", "resume", op))["deferred"]
    assert not json.loads(cli("diff", "-f", file))["change"]
    b.published = True
    assert json.loads(cli("apply", "-f", file))["ready"]
    file.write_text(content.replace("guest_port = 80", "guest_port = 81"))
    cli("apply", "-f", file, code=2)
    assert len(WRITES) == 1 and WRITES.pop()[2] == "forward_apply"


def bundle_checks(d, b):
    folder = d / "bundle"
    folder.mkdir()
    def entry(name, *deps):
        return ('apiVersion = "nos/v1alpha1"\nkind = "NodeSettings"\n[metadata]\nname = "%s"\n' % name +
                ('depends_on = %s\n' % json.dumps(deps) if deps else '') +
                '[spec]\nlog_level = 4\n')
    source, independent, dependent = [folder / x for x in ["b.toml", "a.toml", "c.toml"]]
    cmd = ["apply", "-f", folder, "--via", "a"]
    source.write_text(entry("b"))
    before = len(CHECKPOINTS)
    link = folder / "alias.toml"
    independent.write_text(entry("a"))
    standalone = d / "outside.toml"
    standalone.write_text(entry("c"))
    link.symlink_to(standalone)
    cli(*cmd, code=2)
    link.unlink()
    for i in range(31):
        (folder / ("%02d.toml" % i)).write_text(entry("member%d" % i))
    cli(*cmd, code=2)
    for i in range(31):
        (folder / ("%02d.toml" % i)).unlink()
    independent.write_text(entry("b"))
    cli(*cmd, code=2)  # Duplicate identity.
    independent.write_text(entry("a"))
    dependent.write_text(entry("c", "missing.toml"))
    cli(*cmd, code=2)
    dependent.write_text(entry("c", source.name))
    cli("apply", "-f", dependent, code=2)
    source.write_text(entry("b", dependent.name))
    cli(*cmd, code=2)
    source.write_text(entry("b"))
    dependent.write_text(entry("not-enrolled"))
    cli(*cmd, code=2)  # All targets must resolve before the first write.
    dependent.write_text(entry("c", source.name))
    diff = json.loads(cli("diff", "-f", folder, "--exit-code", code=5))
    assert diff["change"] and [s["file"] for s in diff["items"]] == ["a.toml", "b.toml", "c.toml"]
    assert json.loads(cli(*cmd, "--dry-run"))["items"] == diff["items"]
    assert not WRITES and before == len(CHECKPOINTS)
    b.block_settings = True
    result = json.loads(cli(*cmd, code=4))
    assert not result["complete"] and [s["state"] for s in result["items"]] == ["applied", "failed", "blocked"]
    assert [w[0] for w in WRITES] == ["a"]
    op = str(result["operation"])
    saved = json.loads(cli("operation", "get", op))
    assert saved["items"] == result["items"] and "log_level" not in json.dumps(saved)
    resume = ["operation", "resume", op, "-f", folder]
    b.block_settings = False
    cli("operation", "resume", op, code=2)
    independent.write_text(entry("a") + "# reviewed differently\n")
    cli(*resume, code=2)
    independent.write_text(entry("a"))
    assert [w[0] for w in WRITES] == ["a"]
    NODES["a"].level = 2
    cli(*resume, code=2)  # A completed step has drifted and cannot be replayed.
    assert NODES["a"].level == 2 and len(WRITES) == 1
    NODES["a"].level = 4
    original, b.level = b.level, 5
    cli(*resume, code=2)  # Preserve the pending node's original comparison too.
    b.level = original
    assert json.loads(cli(*resume))["complete"]
    assert [w[0] for w in WRITES] == ["a", "b", "c"]
    assert not json.loads(cli("diff", "-f", folder, "--exit-code"))["change"]
    assert json.loads(cli(*cmd))["complete"]
    independent.unlink()
    assert json.loads(cli(*cmd))["complete"]
    assert len(WRITES) == 3 and NODES["a"].level == 4
    before = len(CHECKPOINTS)
    assert json.loads(cli(*cmd, "--wait"))["complete"] and len(CHECKPOINTS) == before
    WRITES.clear()


def operations(d, a, b, c):
    manifest = d / "app.toml"
    manifest.write_text('apiVersion = "nos/v1alpha1"\nkind = "VNet"\n[metadata]\nname = "app"\n'
                        '[spec]\nsubnet = "10.20.0.0/24"\nmtu = 1400\nencrypt = true\n')
    cli("diff", "-f", manifest, "--exit-code", code=5)
    cli("apply", "-f", manifest, "--dry-run")
    assert not WRITES
    applied = json.loads(cli("apply", "-f", manifest, "--wait"))
    assert applied["ready"] and WRITES.pop()[2] == "reconcile"
    cli("apply", "-f", manifest)
    b.stale = True
    assert not json.loads(cli("status", "vnet", "app"))["ready"]
    b.stale = False
    cli("wait", "vnet", "app", "--for", "ready", "--timeout", "5s")
    assert not WRITES
    url = "https://example.org/source?private=redact"
    created = json.loads(cli("image", "create", "base", "--node", "a", "--from", url, "--no-wait"))
    cli("operation", "resume", str(created["operation"]))
    assert len(WRITES) == 1 and WRITES.pop()[2] == "image"
    assert all(url not in f.read_text() and f.stat().st_mode & 0o077 == 0 for f in d.rglob("*.json"))
    rows = json.loads(cli("image", "list", "-o", "json"))
    assert [v["name"] for v in rows["images"]] == ["base"]
    cli("image", "delete", "snap", "--confirm", "snap", code=1)
    cli("image", "delete", "root", "--confirm", "root", code=1)
    cli("image", "delete", "base", "--confirm", "other", code=2)
    cli("image", "delete", "base", "--dry-run")
    assert not WRITES
    cli("image", "delete", "base", "--confirm", "base")
    assert WRITES.pop()[2] == "image_delete"
    cli("db", "create", "control", "--nodes", "a,b,c", "--dry-run")
    assert not WRITES
    b.limit = 10
    cli("db", "create", "control", "--nodes", "a,b,c", code=2)
    assert not WRITES
    b.limit = 30
    cli("db", "init", "control", "--via", "a")
    b.joining = True
    for _ in range(2):
        cli("db", "create", "control", "--nodes", "a,b,c")
    assert [w[2] for w in WRITES] == ["init", "member_add", "member_add"]
    WRITES.clear()
    cli("config", "bind-db", "a")
    b.stale = True
    cli("apply", "-f", manifest, "--wait", "--timeout", "2", code=4)
    apply_id = str(json.loads(CHECKPOINTS[-1])["id"])
    report = json.loads(cli("controller", "run", "--once"))
    assert report["pending"] == 1 and not report["completed"]
    b.stale = False
    assert json.loads(cli("controller", "run", "--once"))["completed"] == 1
    b.stale = True
    cli("operation", "resume", apply_id, "--wait", "--timeout", "2", code=4)
    b.stale = False
    assert json.loads(cli("operation", "resume", apply_id, "--wait"))["ready"]
    policy_checks(d, a, b)
    port_checks(d, a, b)
    volume_checks(d, b)
    device_checks(b)
    admission_checks()
    settings_checks(d, b)
    forward_checks(d, b)
    bundle_checks(d, b)
    a.control = b.control = "00" * 16
    cli("operation", "list", code=2)  # cannot revert to the pre-binding journal
    b.control = CONTROL
    # The primary registry seed serves a different control group.
    assert json.loads(cli("db", "status", "control"))["group_id"] == CONTROL
    cli("db", "status", "control", "--via", "a", code=2)
    room = b.ram
    b.ram = 5120
    a.maintenance = c.maintenance = True
    JOURNAL["capacity/b"] = dict(key="capacity/b", reserved_mib=4096, reserved_cpus=1, modified=41)
    budget = ["vm", "create", "budget", "--memory", "3GiB", "--url", url, "--start", "--dry-run"]
    assert json.loads(cli(*budget, code=1))["node"] is None
    b.resident = 4096
    assert json.loads(cli(*budget))["node"] == "b"
    PROBES.clear()
    result = json.loads(cli(*budget, "--cpus", "2"))
    assert result["node"] == "b" and result["computeTransport"] == "ipc"
    assert len(PROBES) == 1 and PROBES[0][1]["name"] == "budget"
    b.incomplete = True
    assert json.loads(cli(*budget, "--cpus", "2"))["computeTransport"] == "direct"
    b.incomplete = False
    del JOURNAL["capacity/b"]
    b.ram, b.resident = room, 0
    a.maintenance = c.maintenance = False
    job = json.loads(cli("vm", "create", "shared-test", "--node", "b", "--url", url, "--no-wait"))
    assert [w[2] for w in WRITES] == ["create"] and all(url not in v for v in CHECKPOINTS)
    WRITES.clear()
    config = d / "second.toml"
    config.write_text((d / "config.toml").read_text())
    config.chmod(0o600)
    second = dict(ENV, NOSCTL_CONFIG=str(config))
    cli("operation", "resume", str(job["operation"]), env=second)
    assert not WRITES
    tracked = json.loads(cli("vm", "create", "recovered", "--node", "b", "--url", url, "--no-wait"))
    assert [w[2] for w in WRITES] == ["create"]
    WRITES.clear()
    saved_boot = b.boot
    b.boot = "different-boot"
    b.job = ("vm", "delete")  # the old job is gone, its durable outcome remains
    observed = json.loads(cli("controller", "run", "--operations-only", "--once", env=second))
    assert observed["completed"] == 1 and not observed["pending"]
    assert json.loads(cli("controller", "run", "--once"))["completed"] == 0
    assert json.loads(cli("operation", "get", str(tracked["operation"])))["outcome"] == "ok"
    b.boot = saved_boot
    b.drop = True
    cli("vm", "create", "lost", "--node", "b", "--url", url, code=4)
    b.drop = False
    lost = json.loads(CHECKPOINTS[-1])
    assert "job-run" not in lost and "sent-run" in lost
    assert json.loads(cli("operation", "resume", str(lost["id"]), env=second))["status"] == "ok"
    assert len(WRITES) == 1 and WRITES.pop()[2] == "create"
    b.before_post = True
    cli("vm", "create", "absent", "--node", "b", "--url", url, code=4)
    b.before_post = False
    absent = json.loads(CHECKPOINTS[-1])
    assert json.loads(cli("controller", "run", "--once"))["pending"] == 1
    assert json.loads(cli("operation", "resume", str(absent["id"]), env=second))["status"] == "not_submitted"
    # Upgrade with a legacy sent marker but no job number.
    del absent["plan"]["dispatch"]
    absent["id"] = 741
    JOURNAL["operations/741"] = dict(key="operations/741", modified=41, value=json.dumps(absent))
    cli("operation", "resolve", "741", "--confirm", "absent", code=2)
    b.boot = "reboot"
    cli("operation", "resolve", "741", "--confirm", "wrong", code=2)
    cli("operation", "resolve", "741", "--confirm", "absent")
    b.boot = saved_boot
    assert not WRITES and not LEASE and all(url not in v for v in CHECKPOINTS)
    a.control = CONTROL
    shard_checks(d, second)
    power_checks(d, b, c, second)
    c.vms[0].update(folder=True, protected=False, state="running")
    # Lose the final placement reply after a live handover. The second
    # client can verify the new owner without starting another transfer.
    guest = c.vms[0]
    saved_root, saved_port = VOLUMES[0].copy(), PORT.copy()
    spec = dict(name=guest["name"], uuid=guest["uuid"], host="c", node=c.index, cluster=CLUSTER,
                restart="here", config_sha256="ab" * 32, cpus=guest["cpus"], memory_mib=guest["memory_mib"])
    key = "resources/vm/" + guest["name"]
    decision = "desired/" + guest["name"]
    JOURNAL[key] = dict(key=key, created=61, modified=61, value=json.dumps(spec))
    JOURNAL[decision] = dict(key=decision, created=61, modified=61, value="running")
    move = ("vm", "migrate", guest["name"], "--from", "c", "--to", "a")
    assert json.loads(cli(*move, "--dry-run"))["managed"]["expected"] == 61
    assert not WRITES
    cli(*move, "--wait", code=4)
    ticket = str(json.loads(CHECKPOINTS[-1])["id"])
    assert json.loads(cli("operation", "resume", ticket, "--wait", env=second))["verified"]
    assert [step for _, _, step, _ in WRITES] == ["placement", "migrate", "settle"]
    assert json.loads(JOURNAL[key]["value"])["host"] == "a"
    del JOURNAL[key], JOURNAL[decision]
    WRITES.clear()
    c.vms.append(a.vms.pop())
    VOLUMES[0].update(saved_root)
    PORT.update(saved_port)
    cli("node", "drain", "c", "--to", "a", "--dry-run")
    cli("node", "drain", "c", "--auto", "--to", "a", "--dry-run", code=2)
    a.ram = b.ram = 128
    evacuate = ("node", "maintenance", "c", "on", "--evacuate")
    cli(*evacuate, code=2)
    cli("node", "maintenance", "c", "off", "--evacuate", code=2)
    assert not c.maintenance and not WRITES
    blocked = json.loads(cli("node", "drain", "c", "--auto", "--dry-run", code=1))
    assert "no eligible destination" in blocked["blockers"][0]
    a.ram = b.ram = 512
    c.vms.append(dict(c.vms[0], name="second", uuid="uuid-second"))
    VOLUMES.append(dict(VOLUMES[0], name="extra", volume=9))
    pair = json.loads(cli("node", "drain", "c", "--auto", "--dry-run"))
    assert sorted(m["destination"]["name"] for m in pair["moves"]) == ["a", "b"]
    c.vms.pop()
    VOLUMES.pop()
    b.ram = 128
    a.ram = 8192
    preview = json.loads(cli("node", "drain", "c", "--auto", "--dry-run"))
    assert preview["automatic"] and preview["moves"][0]["destination"]["name"] == "a"
    assert not WRITES
    c.vms.insert(0, dict(c.vms[0], name="parked", uuid="uuid-off", state="off"))
    planned = json.loads(cli(*evacuate, "--dry-run"))
    assert planned["moves"] == preview["moves"] and not WRITES
    old_volume, old_port = VOLUMES[0].copy(), PORT.copy()
    c.lost_maintenance = True
    cli(*evacuate, "--to", "a", code=4)
    op = str(json.loads(CHECKPOINTS[-1])["id"])
    assert c.maintenance and len(WRITES) == 1
    c.maintenance = False
    cli("operation", "resume", op, code=2)
    assert len(WRITES) == 1
    c.maintenance = True
    result = json.loads(cli("operation", "resume", op, "--wait", env=second))
    assert result["complete"] and result["compute_empty"] and c.maintenance
    assert len(c.vms) == 1 and c.vms[0]["name"] == "parked" and not c.ticket and not c.seal
    cli("node", "maintenance", "c", "off")
    assert not c.maintenance and c.member
    assert [m for _, _, m, _ in WRITES] == ["maintenance", "migrate", "maintenance"]
    WRITES.clear()
    c.vms[:] = [a.vms.pop()]
    VOLUMES[0].update(old_volume)
    PORT.update(old_port)
    c.lost_seal = True
    cli("node", "drain", "c", "--auto", "--wait", code=4)
    drain = str(json.loads(CHECKPOINTS[-1])["id"])
    assert c.ticket and c.seal == c.ticket
    c.maintenance = False
    cli("operation", "resume", drain, code=2)
    c.maintenance = True
    done = json.loads(cli("operation", "resume", drain, "--wait"))
    assert all(done[k] for k in ("admission_closed", "compute_empty", "vnet", "nbs", "complete"))
    b.ram = 8192
    assert [(p, m) for _, p, m, _ in WRITES] == [
        ("cluster", "drain"), ("vm", "drain"), ("vm", "migrate"), ("vnet", "drain"), ("nbs", "drain")]
    WRITES.clear()
    assert json.loads(cli("node", "remove", "c", "--dry-run"))["safeToRemove"]
    a.drop_retire = True
    cli("node", "remove", "c", "--confirm", "c", code=4)
    entries = json.loads(cli("operation", "list"))["operations"]
    op, = [str(x["id"]) for x in entries if x["kind"] == "remove" and not x["complete"]]
    before = len(WRITES)
    recovered = json.loads(cli("controller", "run", "--once", env=second))
    # Only VNet acknowledged. No permission to infer that retirement is done.
    assert recovered["pending"] == 1 and not recovered["completed"] and len(WRITES) == before
    # Changed membership and placement claims invalidate an earlier
    # review. Neither may be skipped when a second workstation resumes.
    c.late_slots = [dict(name="late", stopped=False, member=True, joining=True, group_id="ee" * 16)]
    cli("operation", "resume", op, env=second, code=2)
    c.late_slots = []
    JOURNAL["reservations/node/c"] = dict(key="reservations/node/c", modified=41, value="pending")
    cli("operation", "resume", op, env=second, code=2)
    del JOURNAL["reservations/node/c"]
    assert len(WRITES) == before and c.member
    a.lost_rdb_leave = True
    cli("operation", "resume", op, env=second, code=4)
    state = json.loads(cli("operation", "get", op))
    assert state["vnet"] and state["nbs"] and "registry_ready" not in state
    assert "c" not in DB_MEMBERS and c.member
    a.lost_final = True
    cli("operation", "resume", op, env=second, code=4)
    before = len(WRITES)
    recovered = json.loads(cli("controller", "run", "--once", env=second))
    assert recovered["completed"] == 1 and len(WRITES) == before
    cli("operation", "resume", op, env=second)
    cli("operation", "resume", op)
    assert [p for _, p, _, _ in WRITES] == ["vnet", "nbs", "rdb", "cluster"]
    result = json.loads(cli("operation", "get", op))
    assert result["rdb-0"] and result["registry_ready"] and result["complete"]
    assert not c.member
    WRITES.clear()


def routing_checks(a, b, c):
    def source(*args):
        return json.loads(cli(*args))["source"]

    g = GROUPS["nbs"]
    g["leader"] = "b"
    assert source("nbs", "status") == source("nbs", "cs") == "b"
    assert source("vnet", "list") == "a"
    assert source("nbs", "status", "--via", "a") == "a"
    cli("nbs", "status", "--via", "z", code=2)
    cli("nbs", "status", "--node", "a", "--via", "b", code=2)
    g["unavailable"] = ["b"]
    assert source("nbs", "cs") == "a"
    cli("nbs", "cs", "--via", "b", code=1)
    g["unavailable"] = ["a", "b", "c"]
    cli("nbs", "cs", code=1)
    g["unavailable"] = []
    g["no_inventory"] = ["b"]
    assert source("nbs", "status") == "a"
    g["no_inventory"] = []
    g["stopped"] = ["a", "b"]
    assert source("nbs", "status") == "c"
    assert json.loads(cli("nbs", "status", "--via", "b"))["stopped"]
    g["stopped"] = []
    g["removed"] = {"a", "b"}
    assert source("nbs", "cs") == "c"
    assert json.loads(cli("image", "list", "-o", "json")) == {"images": []}
    cli("nbs", "cs", "--via", "a", code=2)
    cli("nbs", "init", "new", "--dry-run", code=2)
    g["removed"].add("c")
    cli("nbs", "status", code=2)
    assert json.loads(cli("nbs", "init", "new", "--dry-run"))["node"] == "a"
    g["removed"].clear()
    g["split"] = "c"
    cli("nbs", "status", code=2)
    assert source("nbs", "cs", "--via", "c") == "c"
    del g["split"]
    snap = json.loads(cli("nbs", "volume", "snapshot", "root", "--name", "copy", "--dry-run"))
    assert snap["node"] == "c"
    drain = json.loads(cli("nbs", "device", "drain", "part:example", "--dry-run"))
    assert drain["params"]["host"] == "b"
    assert not WRITES
    b.drop = True
    cli("nbs", "volume", "create", "retry", "--size", "1GiB", code=4)
    b.drop = False
    assert len(WRITES) == 1 and WRITES.pop()[:3] == ("b", "nbs", "volume_create")
    del g["leader"]


def wide_checks(a, b, c):
    saved = [dict(n.vms[0]) for n in (a, b, c)]
    a.vms[0].update(id=0, state="running", ip="10.1.1.7", public="192.0.2.11")
    a.relays = [dict(id=0, vm="shared", port=8022, guest_port=22),
                dict(id=0, vm="shared", port=4443, guest_port=443),
                dict(id=0, vm="gone", port=9999, guest_port=42)]
    b.vms[0].update(id=0, state="running", ip="10.1.1.8")
    c.vms[0].update(network="vnet:app", configured_forwards=[dict(port=3022, guest_port=22)])
    c.bindings = [dict(vm="uuid-c", nic=0, network="app", host="c", address="10.8.8.10", public="192.0.2.42")]
    wide = cli("vm", "list", "--wide")
    assert wide == cli("vm", "list", "-o", "wide")
    assert all(x in wide for x in ["FORWARDS", "10.1.1.7", "192.0.2.11", "10.8.8.10", "192.0.2.42", "3022->22 (off)"])
    assert "9999" not in wide and wide.count("4443->443,8022->22") == 1
    assert "8022->22" not in cli("vm", "list", "--node", "b", "--wide")
    a.lost_forwards = True
    assert "?" in cli("vm", "list", "--wide", code=3)
    cli("vm", "list", "--wide", "-o", "json", code=2)
    cli("vm", "list")
    a.lost_forwards = False
    a.relays = c.bindings = []
    for n, vm in zip((a, b, c), saved):
        n.vms[0] = vm


def model_checks(a, b, c):
    assert json.loads(cli("vm", "cpu-models", "--node", "a"))["models"][0]["available"]
    cmd = ["vm", "create", "model-test", "--file", "/images/raw.img", "--cpus", "2", "--memory", "1GiB"]
    cli(*cmd, "--model", "unknown", code=2)
    cli(*cmd, "--cpu-model", "host", "--model", "host", code=2)
    cli(*cmd, "--cpu-model", "IceLake-Server", "--node", "a", "--dry-run", code=1)
    cli(*cmd, "--cpu-model", "IvyBridge", "--tsc-mhz", "2600000000", code=2)
    cli(*cmd, "--cpu-model", "IvyBridge", "--tsc-mhz", "2600", "--tsc-mhz", "2500", code=2)
    ivy = json.loads(cli(*cmd, "--cpu-model", "ivybridge", "--tsc-mhz", "2600", "--node", "b", "--dry-run"))
    assert ivy["params"]["cpu_model"] == "IvyBridge" and "CPU admission" in ivy["checks"]
    assert ivy["params"]["tsc_hz"] == 2_600_000_000 and PROBES[-1][1]["tsc_hz"] == 2_600_000_000
    PROBES.clear()
    plan = json.loads(cli(*cmd, "--cpu-model", "icelake-server", "--avx512", "off", "--no-amx", "--dry-run"))
    assert plan["node"] == "c" and PROBES
    assert all("tsc_hz" not in body for _, body in PROBES)
    assert all(body["cpu_model"] == "IceLake-Server" and body["avx512"] is False
               and body["amx"] is False for _, body in PROBES), plan
    assert not WRITES
    PROBES.clear()
    cli(*cmd, "--model", "IceLake-Server", "--no-avx512", "--sha", "on", "--tsc-mhz", "2600.04")
    assert PROBES and all(probe["tsc_hz"] == 2_600_040_000 for _, probe in PROBES)
    name, provider, method, body = WRITES.pop()
    assert (name, provider, method) == ("c", "vm", "create")
    assert body["cpu_model"] == "IceLake-Server" and body["sha"] and not body["avx512"]
    assert body["tsc_hz"] == 2_600_040_000 and "tsc_mhz" not in body
    PROBES.clear()


def bootstrap_checks(d, a, b):
    # Both servers commit before the response is lost. No controller or
    # local binding exists yet, so the second run must use the pinned host.
    env = dict(ENV, NOSCTL_CONFIG=str(d / "seed.toml"))
    a.member = b.member = False
    cli("config", "create-context", "fresh", "--cert", d / "operator.crt", "--key", d / "operator.key", env=env)
    cli("config", "add-host", "a", "--endpoint", "https://127.0.0.1:%s" % a.server_port, "--pin", a.pin, env=env)
    boot = ["cluster", "bootstrap", "lab", "--node", "a"]
    before = cli("config", "view", env=env)
    a.limit = 10
    cli(*boot, code=2, env=env)
    a.limit = 30
    assert json.loads(cli(*boot, "--dry-run", env=env))["create_control"] and not WRITES
    cli(*boot, code=4, env=env)
    assert a.member and not DB_MEMBERS
    cli("cluster", "bootstrap", "foreign", "--node", "a", env=env, code=2)
    a.lose_control = True
    cli(*boot, code=4, env=env)
    a.lose_control = False
    assert DB_MEMBERS == {"a"} and before == cli("config", "view", env=env)
    result = json.loads(cli(*boot, env=env))
    assert not result["create_registry"] and not result["create_control"]
    bound = cli("config", "view", env=env)
    assert CLUSTER in bound and CONTROL in bound and "seed = true" in bound
    assert [w[1:3] for w in WRITES] == [("cluster", "init"), ("rdb", "init")]
    WRITES.clear()
    DB_MEMBERS.clear()
    b.member = True


def device_checks(b):
    cmd = ["nbs", "device", "add", "part:work", "--node", "b"]
    cli(*cmd, code=2)
    cli(*cmd, "--confirm", "part:other", code=2)
    cli("nbs", "device", "add", "vdb", "--node", "b", "--dry-run", code=2)
    cli("nbs", "device", "add", "part:work", "--via", "a", "--dry-run", code=2)
    assert json.loads(cli(*cmd, "--dry-run"))["change"] and not WRITES
    cmd.extend(["--confirm", "part:work"])
    cli(*cmd, "--wipe", code=2)
    cli(*cmd, "--group-id", "ff" * 16, "--member", "12", code=2)
    cli(*cmd, "--group-id", STORAGE, "--member", "13", code=2)
    b.maintenance = True
    cli(*cmd, code=2)
    b.maintenance = False
    assert not WRITES
    cli(*cmd, code=4)
    receipt = json.loads(cli(*cmd))
    assert not receipt["change"] and receipt["device"] == 1
    assert [w[:3] for w in WRITES] == [("b", "nbs", "device_register")]
    WRITES.clear()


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
    a.busy = 5
    cli(*direct_flags, "host", code=2)
    assert a.busy == 1
    cli(*direct_flags, "vm", "create", "legacy", "https://example.org/a.raw", '{"cpus":2}')
    assert not a.busy and len(WRITES) == 1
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
    bootstrap_checks(d, a, b)
    for n in (a, b, c):
        cli("config", "add-host", n.name, "--endpoint", "https://127.0.0.1:%s" % n.server_port,
            "--pin", n.pin, *(["--seed"] if n != c else []))
    assert "opaque" not in cli("config", "view")
    assert (d / "config.toml").stat().st_mode & 0o077 == 0
    cli("node", "join", "c", "--dry-run")
    cli("node", "join", "c", "--via", "a", "--dry-run")
    assert not WRITES
    a.lose_invitation = True
    cli("node", "join", "c", "--via", "a", code=4)
    op, = json.loads(cli("operation", "list"))["operations"]
    assert op["kind"] == "join" and not op["complete"]
    cli("operation", "resume", str(op["id"]), code=4)
    cli("node", "join", "c", "--via", "a", code=2)
    assert [w[2] for w in WRITES] == ["invite"]
    a.lose_invitation, a.invitations = False, []
    WRITES.clear()
    for _ in range(2):
        cli("node", "join", "c", "--via", "a")
    assert [w[2] for w in WRITES] == ["invite", "join"]
    completed, = [r for r in json.loads(cli("operation", "list"))["operations"] if r["complete"]]
    record = json.loads(cli("operation", "get", str(completed["id"])))
    assert record["job-join"] == 23 and record["admitted"] == 3 and "opaque" not in str(record)
    cli("operation", "resume", str(op["id"]), code=4)  # Cannot attribute a later join to the lost invite.
    WRITES.clear()
    routing_checks(a, b, c)
    wide_checks(a, b, c)
    model_checks(a, b, c)
    placement(d, a, b, c)
    a.quorum = False
    nodes = json.loads(cli("nodes", "-o", "json"))
    assert nodes["complete"] and [n["name"] for n in nodes["items"]] == list("abc")
    a.quorum = True
    # A stalled seed must not consume half of a long job timeout.
    # The second independently pinned seed can serve this request.
    gate = threading.Event()
    a.hold, a.expired = gate, False
    try:
        rows = json.loads(cli("vm", "list", "--node", "b", "--timeout", "24", "-o", "json"))
        assert [v["owner"] for v in rows["items"]] == ["b"]
        assert a.hold is None and not a.expired
    finally:
        gate.set()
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
    assert json.loads(cli("vm", "migrate", "unique", "--to", "a", "--cold", "--dry-run")) == migration
    cli("vm", "migrate", "shared", "--to", "c", "--dry-run", code=2)
    cli("vm", "migrate", "unique", "--to", "c", code=2)
    c.replace_uuid = True
    cli("vm", "migrate", "unique", "--to", "a", code=2)
    c.replace_uuid = False
    assert not WRITES
    old_volume, old_port = dict(VOLUMES[0]), dict(PORT)
    cli("vm", "migrate", "unique", "--to", "a", "--cold", "--wait")
    assert WRITES.pop() == ("c", "vm", "migrate", migration["params"])
    assert not c.vms and a.vms[-1]["uuid"] == "uuid-c"
    c.vms.append(a.vms.pop())
    VOLUMES[0].update(old_volume)
    PORT.update(old_port)
    b.cluster = "00" * 16
    cli("nodes", "--via", "b", code=2)
    cli("vm", "stop", "unique", code=3)
    cli("vm", "migrate", "unique", "--to", "a", code=3)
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
    delete = ["vm", "delete", "shared", "--node", "a", "--dry-run"]
    assert json.loads(cli(*delete, "--preserve-disks"))["params"]["keep_disks"] is True
    assert "keep_disks" not in json.loads(cli(*delete))["params"]
    cli(*delete, "--keep-disks", "--preserve-disks", code=2)
    cli("vm", "create", "guest", "--node", "a", "--file", "/images/raw.img", "--url", "http://example.org", code=2)
    cli("vm", "create", "guest", "--node", "a", "--file", "/images/raw.img", "--dry-run")
    assert not WRITES
    r = json.loads(cli("vm", "stop", "unique", "--no-wait"))
    assert WRITES.pop() == ("c", "vm", "stop", {"name": "unique", "expected_uuid": "uuid-c"})
    cli("wait", r["handle"])
    c.boot = "later"
    cli("cancel", r["handle"], code=2)
    assert not WRITES
    c.old_mds = True
    cli("vm", "create", "guest", "--node", "a", "--image", "nbs:debian", code=2)
    assert not WRITES
    c.old_mds = False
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
    assert not result["change"] and WRITES == [("b", "system", "set_log_level", dict(level=3, expected=1, boot_id=b.boot))]
    WRITES.clear()
    settings.write_text('apiVersion = "nos/v1alpha1"\nkind = "NodeSettings"\n[metadata]\nname = "b"\n[spec]\nlog_level = 2\n')
    cli("diff", "-f", settings, "--exit-code", code=5)
    assert not json.loads(cli("apply", "-f", settings, "--dry-run"))["applied"] and not WRITES
    cli("apply", "-f", settings)
    cli("apply", "-f", settings)
    cli("diff", "-f", settings, "--exit-code")
    assert WRITES == [("b", "system", "set_log_level", dict(level=2, expected=3, boot_id=b.boot))]
    WRITES.clear()
    check = json.loads(cli("node", "remove", "c", "--dry-run", code=1))
    assert check["blockers"] and not check["safeToRemove"]
    assert not WRITES
    a.drop = True
    cli("vm", "stop", "shared", "--node", "a", code=4)
    assert len(WRITES) == 1
    WRITES.clear()
    a.drop = False
    operations(d, a, b, c)
    # Restore the independent partial-inventory fixture.
    c.member = True
    c.vms.append(a.vms.pop())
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
