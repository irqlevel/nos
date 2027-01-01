#!/usr/bin/env python3
"""The cluster's registry between real kernels (plans/cluster.md, C1 and
C2): three nos on a LAN of tests/hub.py's, each with ipcnet.ko and
cluster.ko -- a cluster made on one, the others invited and joined, and
every host's ipcnet pinning every other's key from the registry alone.

- a cluster of a alone, a its leader -- made through the bus, as the
  panel makes it (`mgmt call cluster init`), a second init refused both at
  the shell and through the bus;
- b's status through the bus before it joins: no member, and what an
  invitation asks of it -- its name, the key `ipcnet id` says, its address;
- b invited from a with that key, and joined with the token as a job
  through the bus (`mgmt start cluster join`), as the panel joins: a voter,
  and a and b up to each other;
- c invited from b, a member that does not lead (the command handed to the
  leader), at the port it listens on, one of its own -- every host reaches
  it there, its address said with its port (#99) -- a join with a secret
  not the token's refused; c, invited, b's
  peer and reaching b's member alone -- its pings to b's echo refused -- then
  joined with the token: a, b and c all up to one another, three voters, and
  c's pings to a's echo answered over the connection the registry made;
- the refusals a host makes itself: a second init, another host's token, a
  token used again;
- the provider: `mgmt call cluster hosts` answering as `cluster hosts` does;
- b's maintenance and c's public address, set and taken away, as every host
  says them;
- c moved to a new key while b pings c's echo across it: every ping
  answered, no connection lost on a or b; c's new key the registry's, and
  c's connections made again with it alone; the old key refused when
  invited again;
- all three VMs killed and booted again at once: back from their folders,
  a leader agreed on, three voters, every host up to every other;
- c's log gone, its member file and its `begun` mark kept: its member not
  started as the one it was, and saying so at the load and in `cluster`;
- recover: refused while the majority answers; b and c killed for good, and
  on a -- once it follows no leader -- what it does said, a name not the
  cluster's refused, then a made the one voter and b and c removed; c's old
  key refused, and c installed anew and joined with a new key;
- the leader of the two left removed: the lead handed to the other first,
  which leads alone after, and the removed host's key refused when invited
  again;
- nothing panicked.

    tests/cluster-test.py                  arm64: HVF on an Apple Silicon Mac, TCG otherwise
    tests/cluster-test.py --arch x86_64    KVM where the host has it, from nos-test.iso
    tests/cluster-test.py --arch x86_64 --nosctl out/nosctl/debug/nosctl    HTTPS admission and replicated control
    tests/cluster-test.py --keep           keep the logs and images

Needs a built tree: nos-arm64.img, or for x86-64 an ISO whose command line
has the UDP shell (`make nos-test.iso TEST_ISO_ARGS=udpshell=9100`), and
out/<arch>/modules/{ipcnet,cluster}.ko.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(HERE, file))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


pt = load("pt", "parttest.py")
hubmod = load("hub", "hub.py")
ipct = load("ipct", "ipc-test.py")

HOSTS = ["a", "b", "c"]
# c's ipcnet listens here, not at ipcnet's own 39240 (#99)
C_PORT = 39250
SHELL_PORT = ipct.SHELL_PORT
HUB_BASE = 47800
API_BASE = 47930
FAILED = []
# An address the hub gives nobody: c's public one, as the registry has it
PUBLIC = "198.51.100.7"


class Stop(Exception):
    """A step the rest of the test stands on failed."""


def check(name, ok, detail=""):
    if not pt.check(name, ok, detail):
        FAILED.append(name)
    return ok


def need(name, ok, detail=""):
    """`check`, and the test stopped there should it fail."""
    if not check(name, ok, detail):
        raise Stop(name)


def rootfs(tmp, arch, name, cluster, tag="", port=None, admin=None, storage=False, retirement=False):
    """A root for host `name`: both modules, and hosts.toml naming this host
    alone, in a cluster of its own until it joins one -- listening on `port`
    where one is given -- `tag` telling one install of a host from another."""
    rootdir = os.path.join(tmp, "root-" + name + tag)
    os.makedirs(os.path.join(rootdir, "etc", "ipc"))
    for m in ("ipcnet", "cluster"):
        ko = pt.module_path(arch, m)
        if not os.path.exists(ko):
            sys.exit("no %s -- build the tree first" % ko)
        shutil.copy(ko, os.path.join(rootdir, m + ".ko"))
    with open(os.path.join(rootdir, "etc", "ipc", "hosts.toml"), "w") as f:
        f.write('# cluster-test.py\nname = "%s"\ncluster = "%s"\npeers = []\n' % (name, cluster))
        if port is not None:
            f.write("port = %d\n" % port)
    with open(os.path.join(rootdir, "etc", "rc"), "w") as f:
        f.write("# cluster-test.py\ninsmod /ipcnet.ko\nipcnet start\nipc echo start\ninsmod /cluster.ko\n")
    if admin:
        for module in ("api", "rdb"):
            shutil.copy(pt.module_path(arch, module), rootdir)
        os.makedirs(os.path.join(rootdir, "etc", "api"))
        with open(os.path.join(rootdir, "etc", "net.toml"), "w") as f:
            f.write('dhcp_eth0 = true\nip_eth1 = "10.0.2.15/24"\ndefault = "eth0"\n')
        with open(os.path.join(rootdir, "etc", "api", "clients"), "w") as f:
            f.write("%s admin operator\n" % admin)
        with open(os.path.join(rootdir, "etc", "api", "api.toml"), "w") as f:
            f.write('port = 39234\nlisten = ["eth1"]\nallow_eth1 = ["10.0.2.2"]\n')
        with open(os.path.join(rootdir, "etc", "rc"), "a") as f:
            f.write("insmod /rdb.ko db=control\ninsmod /api.ko\napi start\n")
    if storage:
        for module in ("nbs-mds", "nbs-cs"):
            shutil.copy(pt.module_path(arch, module), rootdir)
        with open(os.path.join(rootdir, "etc", "rc"), "a") as f:
            f.write("insmod /nbs-mds.ko compact=4096\ninsmod /nbs-cs.ko\n")
        if name == "a":
            os.makedirs(os.path.join(rootdir, "lib"), exist_ok=True)
            shutil.copy(pt.module_path(arch, "hv"), rootdir)
            shutil.copy(os.path.join(ROOT, "out", arch, "hvboot"), os.path.join(rootdir, "lib"))
            with open(os.path.join(rootdir, "etc", "rc"), "a") as f:
                f.write("insmod /hv.ko\nhv on\n")
    if retirement:
        for module in ("nbs-mds", "vnet", "hv"):
            shutil.copy(pt.module_path(arch, module), rootdir)
        with open(os.path.join(rootdir, "etc", "rc"), "a") as f:
            f.write("insmod /nbs-mds.ko\ninsmod /vnet.ko\ninsmod /hv.ko\nhv on\n")
    image = os.path.join(tmp, "root-%s%s.img" % (name, tag))
    subprocess.run([os.path.join(ROOT, "scripts", "mkrootfs.sh"), image, "64", rootdir, "1024"], cwd=ROOT, check=True,
                   stdout=subprocess.DEVNULL)
    return image


def key_of(sh):
    m = re.search(r"\b([0-9a-f]{64})\b", sh.run("ipcnet id"))
    return m.group(1) if m else None


def json_of(out):
    m = re.search(r"(\{.*\})", out or "", re.S)
    try:
        return json.loads(m.group(1)) if m else None
    except ValueError:
        return None


def job_done(sh, out, secs=90):
    """The job `mgmt start` said it started in `out`, followed to its end:
    `mgmt job`'s last answer -- its record, its log and its result -- or
    None where it did not end in `secs`."""
    m = re.search(r"mgmt: job (\d+) started", out)
    if not m:
        return None
    end = time.time() + secs
    while time.time() < end:
        got = sh.run("mgmt job %s" % m.group(1))
        if re.search(r"^job %s \S+ done " % m.group(1), got, re.M):
            return got
        time.sleep(1)
    return None


def token_of(out):
    m = re.search(r"cluster join (nos1-[0-9a-f]+)", out)
    return m.group(1) if m else None


def hosts_of(sh):
    """`cluster hosts` as (name, node, vote) each."""
    return re.findall(r"^\s+(\S+)\s+node (\d+)\s+(\w+)", sh.run("cluster hosts"), re.M)


def host_line(sh, name):
    """A host's line of `cluster hosts`."""
    m = re.search(r"^\s+%s\s+node .*$" % re.escape(name), sh.run("cluster hosts"), re.M)
    return m.group(0) if m else ""


def voters(sh):
    return sorted(h[0] for h in hosts_of(sh) if h[2] == "voter")


def leader_of(sh):
    """The leader a host's member follows, by name -- None while it has none."""
    m = re.search(r"^cluster: \S+ -- node \d+, \w+, term \d+, leader (\S+),", sh.run("cluster"), re.M)
    return m.group(1) if m and m.group(1) != "none" else None


def all_up(pairs):
    return all(ipct.peer_up(s, o) for s, o in pairs)


def volume_checks(run, tmp, guids, shell):
    """Use a fresh scratch partition on each of the three NOS hosts."""
    run("nbs", "init", "storage")
    for host in HOSTS[1:]:
        run("nbs", "host", "add", host, "--wait")
    state = json.loads(run("nbs", "status"))
    need("automatic NBS status finds a confirmed member", state["member"] and state["members"] == 3, state)
    need("forced NBS member reports its own role", json.loads(run("nbs", "status", "--via", "b"))["member"])
    for name, guid in zip(HOSTS, guids):
        ident = "part:" + str(guid)
        cmd = ["nbs", "device", "add", ident, "--node", name]
        plan = json.loads(run(*cmd, "--dry-run"))
        need(name + " sees a free partition on the intended member",
             plan["change"] and plan["device"] is None and plan["host"] == name and plan["id"] == ident, plan)
        stale = dict(device=ident, group_id=plan["group_id"], member=int(plan["member"]) ^ 1)
        run("call", "nbs", "device_register", json.dumps(stale), "--node", name, code=1)
        need("stale registration and preview left the disk unregistered",
             json.loads(run(*cmd, "--dry-run"))["change"])
        cmd.extend(["--confirm", ident, "--group-id", plan["group_id"], "--member", str(plan["member"])])
        registered = json.loads(run(*cmd))
        again = json.loads(run(*cmd))
        need(name + " confirmed one registration even after a retry",
             registered["change"] and not again["change"] and registered["device"] == again["device"], again)
    path = os.path.join(tmp, "volume.toml")
    status = ["status", "nbsvolume", "work", "--via", "b"]
    empty = json.loads(run(*status))
    need("the missing disk has a confirmed allocation cursor", empty["volume"] is None and empty["next_volume"] > 0)
    header = ('apiVersion = "nos/v1alpha1"\nkind = "NBSVolume"\n[metadata]\nname = "work"\n'
              'group_id = "{group_id}"\nid = {next_volume}\n').format(**empty)
    create_id = uuid.uuid4().hex
    with open(path, "w") as f:
        f.write(header + 'expected_mib = 0\ncreate_id = "' + create_id +
                '"\n[spec]\npreferred_host = "a"\nsize_mib = 8\n')
    cmd = ["apply", "-f", path, "--via", "c"]
    plan = json.loads(run(*cmd, "--dry-run"))
    need("volume preview leaves allocation untouched", plan["action"] == "create" and
         json.loads(run(*status))["volume"] is None)
    made = json.loads(run(*cmd, "--wait"))
    again = json.loads(run(*cmd))
    need("reapply finds the same healthy disk", made["ready"] and made["create_id"] == create_id and
         again["volume"]["volume"] == empty["next_volume"] and again["committed_mib"] == 8, again)
    data = shell.run("nbs io write work 0 65536 0x5a")
    need("a writes to the original disk", "65536 bytes of 0x5a written" in data, data)
    active = json.loads(run(*status))["volume"]
    with open(path, "w") as f:
        f.write(header + 'expected_mib = 8\ngeneration = %s\n[spec]\nsize_mib = 16\n' % active["generation"])
    plan = json.loads(run("diff", "-f", path, "--via", "b"))
    need("diff warns about the live attachment", plan["action"] == "grow" and plan["check_guest_size"], plan)
    grown = json.loads(run(*cmd, "--wait"))
    disk = grown["volume"]
    need("one expansion preserves the writer and generation", grown["ready"] and grown["check_guest_size"] and
         grown["committed_mib"] == 16 and disk["writer"] == "a" and disk["generation"] == active["generation"] and
         disk["writer_stamp"] == active["writer_stamp"] and disk["volume"] == active["volume"], grown)
    data = shell.run("nbs io read work 0 65536")
    need("the existing session still reads its data", "0x5ax65536" in data, data)
    shell.run("nbs io detach work")
    data = shell.run("nbs io read work 12582912 4096")
    need("a new session sees zeroes in the added space", "0x00x4096" in data, data)
    need("repeating growth has no effect", not json.loads(run("diff", "-f", path, "--exit-code"))["change"])
    # New volumes in one directory take consecutive numbers in allocation
    # order even when their filenames sort the other way.
    bundle = os.path.join(tmp, "disks")
    os.mkdir(bundle)
    first = grown["next_volume"]
    for i, name in enumerate(("logs", "cache")):
        with open(os.path.join(bundle, name + ".toml"), "w") as f:
            f.write('apiVersion = "nos/v1alpha1"\nkind = "NBSVolume"\n[metadata]\nname = "%s"\n'
                    'group_id = "%s"\nid = %d\nexpected_mib = 0\ncreate_id = "%s"\n'
                    '[spec]\npreferred_host = "b"\nsize_mib = 4\n' %
                    (name, empty["group_id"], first+i, uuid.uuid4().hex))
    plan = json.loads(run("apply", "-f", bundle, "--dry-run"))
    need("the directory orders allocations before committing either",
         [x["file"] for x in plan["items"]] == ["logs.toml", "cache.toml"] and
         json.loads(run(*status))["next_volume"] == first, plan)
    applied = json.loads(run("apply", "-f", bundle, "--wait"))
    need("two consecutive guarded allocations completed",
         applied["complete"] and all(item["state"] == "applied" for item in applied["items"]), applied)
    journal = json.loads(run("operation", "get", str(applied["operation"])))
    need("the shared bundle journal kept both results",
         journal["complete"] and journal["items"] == applied["items"], journal)
    need("a second directory apply consumes no numbers",
         json.loads(run("apply", "-f", bundle))["complete"] and json.loads(run(*status))["next_volume"] == first + 2)
    # All three first partitions are smaller than the next volume. Its
    # failed proposal must neither consume an ID nor undo unrelated work.
    retry = os.path.join(tmp, "retry")
    os.mkdir(retry)
    with open(os.path.join(retry, "disk.toml"), "w") as f:
        f.write('apiVersion = "nos/v1alpha1"\nkind = "NBSVolume"\n[metadata]\nname = "large"\n'
                'group_id = "%s"\nid = %d\nexpected_mib = 0\ncreate_id = "%s"\n'
                '[spec]\npreferred_host = "a"\nsize_mib = 128\n' %
                (empty["group_id"], first + 2, uuid.uuid4().hex))
    levels = {}
    for host in ("a", "c"):
        current = json.loads(run("-o", "json", "node", "config", "get", host))["log_level"]
        levels[host] = 0 if current else 1
        with open(os.path.join(retry, host + ".toml"), "w") as f:
            f.write('apiVersion = "nos/v1alpha1"\nkind = "NodeSettings"\n[metadata]\nname = "%s"\n' % host)
            if host == "c":
                f.write('depends_on = ["disk.toml"]\n')
            f.write('[spec]\nlog_level = %d\n' % levels[host])
    partial = json.loads(run("apply", "-f", retry, code=4))
    need("the refused allocation blocks only its dependent",
         [x["state"] for x in partial["items"]] == ["applied", "blocked", "failed"] and
         json.loads(run(*status))["next_volume"] == first + 2, partial)
    parent = str(partial["operation"])
    saved = json.loads(run("operation", "get", parent))
    child = str(saved["plan"]["children"][2])
    need("the parent identifies the unfinished disk operation",
         json.loads(run("operation", "get", child))["plan"]["bundle_id"] == partial["operation"])
    for name, guid in zip(HOSTS, guids):
        spare = uuid.uuid5(guid, "spare")
        ident = "part:" + str(spare)
        run("nbs", "device", "add", ident, "--node", name, "--confirm", ident)
    resumed = json.loads(run("operation", "resume", parent, "-f", retry))
    record = json.loads(run("operation", "get", parent))
    need("resume completes the original child and preserves evidence of the refusal",
         resumed["complete"] and record["complete"] and "failed-2" in record and "blocked-1" in record and
         json.loads(run("operation", "get", child))["accepted"] == first + 2, record)
    need("the independent and dependent runtime settings are both installed",
         all(json.loads(run("-o", "json", "node", "config", "get", h))["log_level"] == n for h, n in levels.items()))
    return create_id


def root_disk_checks(run, tmp, shell):
    """The VM owns only the exact clone it allocated."""
    def volumes():
        return {v["name"]: v for v in json.loads(run("nbs", "volume", "list"))["volumes"]}

    run("nbs", "volume", "create", "base", "--size", "4MiB")
    run("nbs", "volume", "freeze", "base", "--confirm", "base")
    create = ["vm", "create", "own", "--node", "a", "--image", "nbs:base", "--memory", "64MiB", "--cpus", "1"]
    delete = ["vm", "delete", "own", "--node", "a", "--confirm", "own"]
    data = os.path.join(tmp, "user-data.yaml")
    with open(data, "w") as f:
        f.write("#cloud-config\nhostname: disk-test\n")
    run(*create, "--user-data-file", data)
    need("cloud-init data reaches the VM folder", "hostname: disk-test" in shell.run("cat /vms/own/user-data"))
    before = volumes()["own"]["volume"]
    run("vm", "delete", "own", "--node", "a", "--dry-run")
    need("vm delete preview preserves its NBS clone", volumes()["own"]["volume"] == before)
    attached = shell.run("nbs io write own 0 4096 0x31")
    need("another writer holds the VM disk", "4096 bytes" in attached, attached)
    run(*delete, code=1)
    need("delete refuses an attached root before local cleanup",
         volumes()["own"]["volume"] == before and "hostname: disk-test" in shell.run("cat /vms/own/user-data"))
    shell.run("nbs io detach own")
    run(*delete)
    need("only the owned root was removed", "own" not in volumes() and volumes()["base"]["kind"] == "image")
    run(*create)
    run(*delete, "--preserve-disks")
    need("a preserved root survives and reuse allocated a fresh ID", volumes()["own"]["volume"] != before)
    shell.run("hv create external /lib/hvboot mem=64 disk=nbs:own")
    run("vm", "delete", "external", "--node", "a", "--confirm", "external")
    need("an externally attached disk survives VM deletion", "own" in volumes())
    run(*create, "--onto", "nbs:custom")
    run(*delete)
    need("a custom clone name is handled independently", "custom" not in volumes() and "own" in volumes())
    run(*create, "--onto", "nbs:changed")
    run("nbs", "volume", "delete", "changed", "--confirm", "changed")
    run("nbs", "volume", "create", "changed", "--size", "4MiB")
    replacement = volumes()["changed"]["volume"]
    run(*delete, code=1)
    run(*delete, "--preserve-disks")
    need("a replacement volume with the same name survives", volumes()["changed"]["volume"] == replacement)


def nosctl_cluster(binary, tmp, logs, rounds, kill, boot, addressed, guids, shell, retirement):
    """Use a separate user-mode NIC for HTTPS. All consensus traffic goes over the LAN."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("NOSCTL_")}
    command = [binary, "--config", os.path.join(tmp, "config.toml")]

    def run(*args, code=0):
        result = subprocess.run([*command, "--timeout", "90", *args], env=env, text=True,
                                stdout=subprocess.PIPE, timeout=100)
        if result.returncode != code:
            raise RuntimeError("nosctl %s exited %d, expected %d" % (args[0], result.returncode, code))
        return result.stdout

    def ready(name, exclude=None):
        result = subprocess.run([*command, "--timeout", "8", "db", "status", "control", "--via", name],
                                env=env, capture_output=True, text=True, timeout=15)
        if result.returncode:
            return False
        state = json.loads(result.stdout)
        return (state["group_id"] == group["group_id"] and state["stable"] and
                any(h["leader"] and h["host"] != exclude for h in state["hosts"]))

    run("config", "create-context", "lab", "--cert", os.path.join(tmp, "operator.crt"),
        "--key", os.path.join(tmp, "operator.key"))
    for i, name in enumerate(HOSTS):
        need("API listening on " + name, pt.wait_log(logs[i], "api: serving port", 30))
        with open(logs[i], errors="replace") as f:
            pin = re.search(r"api: serving port \d+ .*?host key ([0-9a-f]{64})", f.read())
        need("API identity on " + name, pin)
        run("config", "add-host", name, "--endpoint", "https://127.0.0.1:%d" % (API_BASE + i),
            "--pin", pin.group(1), "--seed")
    if guids:
        seed = ["cluster", "bootstrap", "lab", "--node", "a"]
        plan = json.loads(run(*seed, "--dry-run"))
        original = json.loads(run(*seed))
        again = json.loads(run(*seed))
        need("bootstrap initialized the reviewed registry and control database once",
             plan["create_registry"] and plan["create_control"] and
             original["create_registry"] and original["create_control"] and
             not again["create_registry"] and not again["create_control"] and
             all(original[k] and original[k] == again[k] for k in ("cluster_id", "control_id")), again)
        run("cluster", "bootstrap", "other", "--node", "a", code=2)
        run("cluster", "bootstrap", "lab", "--node", "b", code=2)
    else:
        run("cluster", "init", "lab", "--node", "a")
        run("config", "bind", "a")
        run("db", "init", "control", "--via", "a")
        run("config", "bind-db", "a")
    for number, name, via in ((2, "b", "a"), (3, "c", "b")):
        row = json.loads(run("node", "join", name, "--via", via))
        need(name + " confirmed locally and through " + via, row["name"] == name and row["node"] == number, row)
        again = json.loads(run("node", "join", name))
        need(name + " retained its node number on repeat", again["node"] == number, again)
    rows = json.loads(run("operation", "list"))["operations"]
    need("two completed join records", len(rows) == 2 and all(r["kind"] == "join" and r["complete"] for r in rows), rows)
    group = json.loads(run("db", "create", "control", "--nodes", "a,b,c"))
    need("three stable control replicas", group["stable"] and len(group["hosts"]) == 3 and
         all(h["vote"] == "voter" for h in group["hosts"]), group)
    run("db", "put", "control", "user/probe", "replicated", "--expected", "0", "--via", "b")
    for name in HOSTS:
        row = json.loads(run("db", "get", "control", "user/probe", "--via", name))
        need(name + " confirms the replicated value", row["value"] == "replicated", row)
    for r in rows:
        record = run("operation", "get", str(r["id"]))
        need("no invitation token in the shared journal", "nos1-" not in record and '"token"' not in record)
        host = json.loads(run("operation", "resume", str(r["id"]), "--via", "a", "--wait"))
        need("a completed admission verifies against its original node", host["node"] == json.loads(record)["admitted"])

    if guids:
        run("cluster", "bootstrap", "lab", "--node", "a", code=2)
        receipt = volume_checks(run, tmp, guids, shell)
        rows = json.loads(run("operation", "list"))["operations"]
        need("four disks, one growth and two directories with no duplicate operations", len(rows) == 9 and
             sum(r["kind"] == "volume_apply" and r["complete"] for r in rows) == 5 and
             sum(r["kind"] == "bundle" and r["complete"] for r in rows) == 2, rows)
        root_disk_checks(run, tmp, shell)
        rows = json.loads(run("operation", "list"))["operations"]

    # Competing clients arrive through different members. The winning
    # marker and the counter must both commit exactly once for each key.
    winners = {}
    files = {name: os.path.join(tmp, "race-" + name + ".json") for name in HOSTS}

    def txn(name):
        start = time.monotonic()
        result = json.loads(run("db", "txn", "control", "-f", files[name], "--via", name))
        return result, time.monotonic() - start

    with open(files["a"], "w") as f:
        json.dump(dict(compare=[], success=[dict(op="counter", key="user/wins", value=0)], failure=[]), f)
    txn("a")

    def race(index, hosts):
        key = "user/round/%d" % index
        for name in hosts:
            with open(files[name], "w") as f:
                json.dump(dict(compare=[dict(op="modified", key=key, revision=0)],
                               success=[dict(op="put", key=key, value=name),
                                        dict(op="add", key="user/wins", delta=1, min=0, max=rounds + 1)],
                               failure=[]), f)
        with ThreadPoolExecutor(len(hosts)) as workers:
            attempts = list(workers.map(txn, hosts))
        effects = sorted((r["matched"], r["changed"]) for r, _ in attempts)
        need("one two-key commit in round %d" % index,
             effects == [(False, 0)] * (len(hosts) - 1) + [(True, 2)], attempts)
        winners[key] = next((name, r["revision"]) for name, (r, _) in zip(hosts, attempts) if r["matched"])
        return [duration for _, duration in attempts]

    samples = []
    start = time.monotonic()
    for i in range(rounds):
        samples.extend(race(i, HOSTS))
    elapsed = time.monotonic() - start
    samples.sort()
    size = len(samples)
    print("RDB CAS: %d attempts, %d winning commits, %.2f s, %.2f attempts/s, p50 %.1f ms, p95 %.1f ms" %
          (size, rounds, elapsed, size / elapsed, 1000 * samples[(size-1)//2], 1000 * samples[(95*size-1)//100]),
          flush=True)

    status = json.loads(run("db", "status", "control", "--via", "b"))
    leaders = [h["host"] for h in status["hosts"] if h["leader"] and h["vote"] == "voter"]
    need("an elected RDB leader", len(leaders) == 1, status)
    leader = leaders[0]
    peers = [h for h in HOSTS if h != leader]
    i = HOSTS.index(leader)
    kill(i)
    need("survivors elect a leader after stopping " + leader, ipct.wait_for(lambda: ready(peers[0], leader), 60, 1))
    race(rounds, peers)
    log = boot(i)
    need("the stopped replica boots its old disk", pt.wait_log(log, "boot: complete", 300) and addressed(i))
    need("the restarted replica rejoins control", ipct.wait_for(lambda: ready(leader), 90, 1))
    for name in HOSTS:
        count = json.loads(run("db", "get", "control", "user/wins", "--via", name))
        need(name + " confirms the same counter after leader loss", int(count["as_u64"]) == rounds + 1, count)
        scan = json.loads(run("db", "scan", "control", "--prefix", "user/round/", "--via", name))
        actual = {r["key"]: (r["value"], r["modified"]) for r in scan["entries"]}
        need(name + " kept every winner and revision", actual == winners, actual)
    recovered = json.loads(run("operation", "list"))["operations"]
    need("the join journal survived leader loss", recovered == rows, recovered)
    if guids:
        disk = json.loads(run("wait", "nbsvolume", "work", "--for", "ready", "--via", leader))
        need("the rebooted member confirms the original creation and new size",
             disk["create_id"] == receipt and disk["committed_mib"] == 16, disk)
    if retirement:
        for provider, group_name in (("vnet", "fabric"), ("nbs", "storage")):
            run(provider, "init", group_name, "--via", "a")
            for host in HOSTS[1:]:
                run(provider, "host", "add", host, "--via", "a", "--wait")
        drain = ["node", "drain", "c", "--via", "b", "--auto"]
        review = json.loads(run(*drain, "--dry-run"))
        need("drain reviewed all local groups",
             len(review["databases"]) == 1 and all(int(review[k]["member"]) > 0 for k in ("vnet", "nbs")), review)
        sealed = json.loads(run(*drain, "--wait"))
        need("the empty host has both evacuation receipts", all(sealed[k] for k in ("admission_closed", "compute_empty", "vnet", "nbs", "complete")))
        remove = ["node", "remove", "c", "--via", "b"]
        need("the evacuated host is removable", json.loads(run(*remove, "--dry-run"))["safeToRemove"])
        result = json.loads(run(*remove, "--confirm", "c"))
        need("registry retirement follows database removal", result["rdb-0"] and result["registry_ready"] and result["complete"])
        for host in HOSTS[:2]:
            state = json.loads(run("db", "status", "control", "--via", host))
            need(host + " confirms only the two remaining voters",
                 state["stable"] and {h["host"] for h in state["hosts"]} == {"a", "b"}, state)
        need("confirmation survives another client",
             json.loads(run("operation", "get", str(result["id"]))) == result)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--arch", choices=["x86_64", "aarch64"], default="aarch64")
    ap.add_argument("--nosctl", help="x86-64: run the HTTPS admission and RDB scenario with this binary")
    ap.add_argument("--volumes", action="store_true", help="with --nosctl, grow a disk on three NBS replicas")
    ap.add_argument("--retirement", action="store_true", help="with --nosctl, evacuate and retire an idle third host")
    ap.add_argument("--rounds", type=int, default=3, help="three-client CAS rounds with --nosctl")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--iso", default=os.path.join(ROOT, "nos-test.iso"),
                    help="x86-64: an ISO whose command line has udpshell=%d" % SHELL_PORT)
    args = ap.parse_args()
    if not 1 <= args.rounds <= 256:
        ap.error("expected 1 to 256 rounds")
    if args.retirement and (not args.nosctl or args.volumes):
        ap.error("--retirement requires --nosctl and a separate run without --volumes")
    if args.volumes and not args.nosctl:
        ap.error("--volumes needs --nosctl")
    if args.nosctl and args.arch != "x86_64":
        ap.error("--nosctl uses two PCI NICs, pass --arch x86_64")
    accel = ipct.accel_of(args.arch)
    if args.arch == "x86_64" and not os.path.exists(args.iso):
        sys.exit("no %s -- make nos-test.iso TEST_ISO_ARGS=udpshell=%d" % (args.iso, SHELL_PORT))
    tmp = tempfile.mkdtemp(prefix="nos-cluster-")
    print("cluster-test: %s, %s, scratch in %s" % (args.arch, accel, tmp), flush=True)
    ip = hubmod.Hub.ip
    admin = None
    if args.nosctl:
        admin = subprocess.check_output([args.nosctl, "keygen", "operator", tmp], text=True).split()[0]
    images = [rootfs(tmp, args.arch, h, os.urandom(16).hex(), port=C_PORT if h == "c" else None,
                     admin=admin, storage=args.volumes, retirement=args.retirement) for h in HOSTS]
    guids = [uuid.uuid4() for _ in HOSTS] if args.volumes else []
    pools = []
    for guid in guids:
        path = os.path.join(tmp, str(guid) + ".img")
        ids = [guid, uuid.uuid5(guid, "spare")]
        pt.gpt_image(path, size_mb=256, parts=[(2048, 120 * 2048 - 1), (128 * 2048, 248 * 2048 - 1)],
                     unique=lambda i: ids[i].bytes_le, disk_guid=uuid.uuid4().bytes_le, marked=False)
        pools.append(path)
    n = len(HOSTS)
    hub = hubmod.Hub(n, HUB_BASE, shell_port=SHELL_PORT).start()
    procs, logs = [None] * n, []

    def boot(i):
        log = os.path.join(tmp, "serial-%s-%d.log" % (HOSTS[i], len(logs)))
        logs.append(log)
        cmd = ipct.qemu(args.arch, accel, images[i], log, hub, i, args.iso, disks=pools[i:i+1])
        if args.nosctl:
            cmd += ["-device", "virtio-net-pci,netdev=api,disable-legacy=on,disable-modern=off",
                    "-netdev", "user,id=api,restrict=on,hostfwd=tcp:127.0.0.1:%d-:39234" % (API_BASE + i)]
        procs[i] = subprocess.Popen(cmd, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return log

    def kill(i):
        if procs[i]:
            pt.kill(procs[i])
            procs[i] = None
        # Its address asked again as it boots: the shell's datagrams before
        # it has one are lost, and the shell's client does not send again
        hub.acked.discard(i)

    def addressed(i):
        """VM i booted again and its address given: its shell answers."""
        ok = ipct.wait_for(lambda: i in hub.acked, 60)
        time.sleep(1)
        return ok

    def scenario():
        boot_logs = [boot(i) for i in range(n)]
        for i in range(n):
            if not check("%s boots" % HOSTS[i], pt.wait_log(boot_logs[i], "boot: complete", 300)):
                return 1
        for i in range(n):
            check("%s asks the hub for its address" % HOSTS[i], ipct.wait_for(lambda: i in hub.acked, 60))
        time.sleep(1)
        a, b, c = [ipct.Shell(hub.shell(i)) for i in range(n)]
        for i, sh in enumerate((a, b, c)):
            out = sh.run("ipcnet")
            check("%s serves, started by /etc/rc, with no peers yet" % HOSTS[i],
                  "-- serving" in out and not re.search(r"^  \S", out, re.M), out)

        if args.nosctl:
            return nosctl_cluster(args.nosctl, tmp, boot_logs, args.rounds, kill, boot, addressed, guids, a, args.retirement)

        # -- a cluster of a alone, made through the bus as the panel makes it --
        out = a.run('mgmt call cluster init {"name":"test"}')
        js = json_of(out)
        need("a makes the cluster through the bus: its name, a and node 1 answered",
             js is not None and js.get("cluster") == "test" and js.get("host") == "a" and js.get("node") == 1, out)
        need("a leads it, its one voter", ipct.wait_for(lambda: voters(a) == ["a"], 10, 0.5))
        out = a.run("cluster init again")
        check("a second init refused", "a member of a cluster already" in out, out)
        out = a.run('mgmt call cluster init {"name":"again"}')
        check("and through the bus: a conflict, said", "mgmt: conflict" in out and "a member of a cluster already" in out,
              out)

        # -- b invited from a, with the key b's ipcnet has, and joined as a job through the bus --
        kb = key_of(b)
        js = json_of(b.run("mgmt call cluster status"))
        me = (js or {}).get("this_host") or {}
        check("b's status through the bus: no member, and what an invitation asks of it -- its name, key and address",
              js is not None and js.get("member") is False and me.get("name") == "b" and me.get("key") == kb
              and me.get("ip") == ip(1) and me.get("port") is None and me.get("serving") is True, js)
        invitation = json_of(a.run('mgmt call cluster invite {"host":"b","ip":"%s","key":"%s"}' % (ip(1), kb)))
        ident = (invitation or {}).get("id")
        need("invite returns the ID of the new invitation", ident is not None, ident)
        wrong_id = 1 if int(ident) != 1 else 2
        out = a.run('mgmt call cluster revoke {"host":"b","id":%d}' % wrong_id)
        check("a stale revoke cannot take back a newer invitation", "invitation changed" in out, out)
        pending = json_of(a.run("mgmt call cluster inventory")) or {}
        check("the invitation is still open by ID", [i["id"] for i in pending.get("invitations", [])] == [ident], pending)
        out = a.run('mgmt call cluster revoke {"host":"b","id":"%s"}' % ident)
        need("revoke by ID succeeds", (json_of(out) or {}).get("host") == "b", out)
        out = a.run("cluster invite b %s %s" % (ip(1), kb))
        tb = token_of(out)
        need("a invites b and prints a token", tb is not None, out)
        out = c.run("cluster join %s" % tb)
        check("c refuses b's token, the invitation not its", "the invitation is for b" in out, out)
        out = job_done(b, b.run('mgmt start cluster join {"token":"%s"}' % tb))
        js = json_of(out)
        need("b joins with it, a job through the bus: node 2 of two hosts",
             out is not None and re.search(r"^job \d+ cluster\.join done ok", out, re.M) is not None
             and js is not None and js.get("host") == "b" and js.get("node") == 2 and js.get("hosts") == 2, out)
        need("b is a voter, as a and b both say",
             ipct.wait_for(lambda: voters(a) == ["a", "b"] and voters(b) == ["a", "b"], 30, 1))
        need("a and b are up to each other",
             ipct.wait_for(lambda: ipct.peer_up(a, "b") and ipct.peer_up(b, "a"), 30, 1))
        out = b.run("cluster join %s" % tb)
        check("b's token used again refused: b is a member", "a member of a cluster already" in out, out)

        # -- c invited from b, which hands it to the leader; a wrong secret refused --
        kc = key_of(c)
        me = (json_of(c.run("mgmt call cluster status")) or {}).get("this_host") or {}
        check("c's status says the port it listens on, its own", me.get("key") == kc and me.get("port") == C_PORT, me)
        out = b.run("cluster invite c %s:%d %s" % (ip(2), C_PORT, kc))
        tc = token_of(out)
        need("b invites c, a member that does not lead", tc is not None, out)
        # The token's bytes in hex after "nos1-": the cluster (16), the
        # member's address (4) and port (2), its key (32), the invitation
        # (8), then the secret -- its first byte changed
        at = len("nos1-") + 2 * (16 + 4 + 2 + 32 + 8)
        wrong = tc[:at] + ("00" if tc[at:at + 2] != "00" else "11") + tc[at + 2:]
        out = c.run("cluster join %s" % wrong)
        check("a join with a secret not the invitation's refused by b", "b refused the join" in out, out)
        # c, invited and not joined, is b's peer -- pinned by the key the
        # invitation named -- and reaches b's member alone, by its name
        need("c and b up to each other, c invited", ipct.wait_for(lambda: ipct.peer_up(c, "b"), 30, 1))
        line = ipct.ipcnet_line(b, "c")
        check("b says c is a host invited, which reaches cluster.raft alone", "(invited: cluster.raft alone)" in line,
              line)
        before = ipct.counter(line, "refused")
        r = ipct.ping(c, "kernel.echo@b", "count=3 timeout=1000")
        line = ipct.ipcnet_line(b, "c")
        check("c's pings to b's echo never answered, each refused by b",
              r is not None and r["answered"] == 0 and ipct.counter(line, "refused") >= before + 3, (r, line))
        out = c.run("cluster join %s" % tc)
        need("c joins with the token, after a join refused", "joined as node 3" in out, out)
        need("three voters, as every host says",
             ipct.wait_for(lambda: all(voters(s) == ["a", "b", "c"] for s in (a, b, c)), 40, 1))
        everyone = ((a, "b"), (a, "c"), (b, "a"), (b, "c"), (c, "a"), (c, "b"))
        need("every host up to every other", ipct.wait_for(lambda: all_up(everyone), 40, 1))
        r = ipct.ping(c, "kernel.echo@a", "count=50 bytes=1000")
        check("c's pings to a's echo, over the connection the registry made, all answered",
              r is not None and r["answered"] == 50 and r["wrong"] == 0, r)
        out = a.run("cluster")
        check("a's member says three hosts, three voters", "3 hosts, 3 voters" in out, out)
        out = a.run("cluster hosts")
        check("c's address said with its port, which every host calls it at",
              re.search(r"^\s+c\s+node 3\s+\w+\s+%s:%d\s" % (re.escape(ip(2)), C_PORT), out, re.M) is not None, out)

        # -- the provider: the bus answering as the command does --
        view = json_of(b.run("mgmt call cluster inventory")) or {}
        here = json_of(a.run("mgmt call cluster status")) or {}
        check("a follower confirms the same registry through a Raft read",
              view.get("confirmed") is True and view.get("applied", 0) > 0 and
              len(view.get("cluster_id", "")) == 32 and view["cluster_id"] == here.get("cluster_id") and
              sorted(h["name"] for h in view["hosts"]) == ["a", "b", "c"], view)
        out = a.run("mgmt call cluster hosts")
        m = re.search(r"(\{.*\})", out, re.S)
        try:
            names = sorted(h["name"] for h in json.loads(m.group(1))["hosts"]) if m else []
        except (ValueError, KeyError):
            names = []
        check("the cluster provider's hosts, through the bus, the three", names == ["a", "b", "c"], out)
        try:
            ports = {h["name"]: h["port"] for h in json.loads(m.group(1))["hosts"]} if m else {}
        except (ValueError, KeyError):
            ports = {}
        check("and c's port, none for the others", ports == {"a": None, "b": None, "c": C_PORT}, out)

        # -- maintenance and an address, as every host says them --
        out = a.run("cluster maintenance b on")
        check("b's maintenance on, from a", "being worked on" in out, out)
        check("every host says b is in maintenance",
              ipct.wait_for(lambda: all("maintenance" in host_line(s, "b") for s in (a, b, c)), 20, 1))
        b.run("cluster maintenance b off")
        check("and every host says it is back",
              ipct.wait_for(lambda: all("maintenance" not in host_line(s, "b") for s in (a, b, c)), 20, 1))
        out = b.run("cluster address c public %s" % PUBLIC)
        check("c's public address set, from b", PUBLIC in out, out)
        check("every host has c's public address",
              ipct.wait_for(lambda: all("public %s" % PUBLIC in host_line(s, "c") for s in (a, b, c)), 20, 1))
        out = c.run("cluster address c public none")
        check("and taken away", ipct.wait_for(lambda: all(PUBLIC not in host_line(s, "c") for s in (a, b, c)), 20, 1),
              out)
        out = a.run("cluster address c ipc none")
        check("c's ipc address never taken away", "not a host's address" in out, out)

        # -- c moved to a new key, b's pings to c's echo running across it --
        old_c = key_of(c)
        ups_before = [ipct.counter(ipct.ipcnet_line(s, "c"), "ups") for s in (a, b)]
        # As many as take some seconds -- a shell's answer is waited for two
        # minutes, and an emulated CPU's round trip is ten times a real one's
        pings = 2000 if accel == "tcg" else 6000
        thread, box = ipct.in_thread(lambda: ipct.ping(b, "kernel.echo@c", "count=%d bytes=200" % pings))
        time.sleep(0.5)
        out = c.run("cluster rekey")
        need("c moves to a new key", "this host's key is" in out and "retired" in out, out)
        thread.join(300)
        r = box.get("r")
        check("b's %d pings to c's echo, across the rekey, every one answered as sent" % pings,
              r is not None and r["answered"] == pings and r["wrong"] == 0 and not r["down"], r)
        ups_after = [ipct.counter(ipct.ipcnet_line(s, "c"), "ups") for s in (a, b)]
        check("no connection with c lost on a or b", ups_after == ups_before and min(ups_after) >= 1,
              (ups_before, ups_after))
        new_c = key_of(c)
        check("c's ipcnet has a new key", new_c is not None and new_c != old_c, (old_c, new_c))
        check("every host's registry has c's new key, and the old one alone gone",
              ipct.wait_for(lambda: all(("key %s..." % new_c[:16]) in host_line(s, "c") and "moving to" not in
                                        host_line(s, "c") for s in (a, b, c)), 20, 1))
        # The connections made again: with the new key alone
        c.run("ipcnet stop")
        c.run("ipcnet start")
        check("c's connections made again with its new key",
              ipct.wait_for(lambda: ipct.peer_up(a, "c") and ipct.peer_up(b, "c"), 40, 1))
        out = a.run("cluster invite x 10.9.0.99 %s" % old_c)
        check("c's old key refused when invited again", "dropped" in out and "nos1-" not in out, out)

        # -- all three killed and booted again at once --
        for i in range(n):
            kill(i)
        relogs = [boot(i) for i in range(n)]
        for i in range(n):
            need("%s boots again" % HOSTS[i], pt.wait_log(relogs[i], "boot: complete", 300) and addressed(i))
        a, b, c = [ipct.Shell(hub.shell(i)) for i in range(n)]
        need("back: a leader agreed on, three voters",
             ipct.wait_for(lambda: leader_of(a) is not None and leader_of(a) == leader_of(b) == leader_of(c)
                           and voters(a) == ["a", "b", "c"], 90, 1))
        need("and every host up to every other", ipct.wait_for(lambda: all_up(everyone), 60, 1))

        # -- c's log gone beside its member file and its begun mark (V1a):
        # never started as the member it was, and saying so --
        c.run("rmmod cluster")
        c.run("rm /etc/cluster/raft")
        out = c.run("insmod /cluster.ko")
        check("c's member, its log gone beside its begun mark, not started as the one it was",
              "holds no log, and this host's member had begun one" in out, out)
        out = c.run("cluster")
        check("and c says so", "did not start" in out and "holds no log" in out, out)
        js = json_of(c.run("mgmt call cluster status"))
        check("and through the bus: no member, and why", js is not None and js.get("member") is False
              and "holds no log" in (js.get("stopped") or ""), js)

        # -- recover: refused while the majority answers; then b and c lost for good --
        out = a.run("cluster recover")
        check("recover refused while the majority answers", "recover is for a cluster whose majority" in out
              or "answers" in out, out)
        kill(1)
        kill(2)
        check("a, its majority gone, follows no leader", ipct.wait_for(lambda: leader_of(a) is None, 30, 1))
        out = a.run("cluster recover")
        check("recover says what it does first", "To go ahead: cluster recover test" in out
              and "the hosts removed: b, c" in out, out)
        out = a.run("cluster recover tset")
        check("a name not the cluster's refused", "not this cluster's name" in out, out)
        out = a.run("cluster recover test")
        need("recover: a the one voter, b and c removed", "one voter now; removed for good: b, c" in out, out)
        need("a leads alone, one host and one voter",
             ipct.wait_for(lambda: re.search(r"leader a, applied \d+, 1 hosts, 1 voters", a.run("cluster")), 20, 1))
        out = a.run("cluster invite c %s %s" % (ip(2), new_c))
        check("c's key refused: c removed for good", "removed" in out and "nos1-" not in out, out)
        # c installed anew: a new key, invited and joined
        images[2] = rootfs(tmp, args.arch, "c", os.urandom(16).hex(), tag="-new")
        need("c, installed anew, boots", pt.wait_log(boot(2), "boot: complete", 300) and addressed(2))
        c = ipct.Shell(hub.shell(2))
        kc = key_of(c)
        out = a.run("cluster invite c %s %s" % (ip(2), kc))
        tc = token_of(out)
        need("a invites the new c", tc is not None, out)
        out = c.run("cluster join %s" % tc)
        need("the new c joins as a new node", "joined as node 4" in out, out)
        need("a and the new c, two voters, up to each other",
             ipct.wait_for(lambda: voters(a) == ["a", "c"] and ipct.peer_up(a, "c") and ipct.peer_up(c, "a"), 40, 1))

        # -- the leader of the two removed: the lead handed on first --
        name = leader_of(a)
        need("a and c agree on a leader", ipct.wait_for(lambda: leader_of(a) in ("a", "c")
                                                         and leader_of(c) == leader_of(a), 30, 1))
        name = leader_of(a)
        lead, other = (a, c) if name == "a" else (c, a)
        rest = "c" if name == "a" else "a"
        out = lead.run("cluster remove %s" % name)
        if "removed" not in out:
            # What each host says of it, before the stop: whether the removal
            # was made after all, its answer lost on the way to the host removed
            for x, who in ((lead, name), (other, rest)):
                for cmd in ("cluster", "cluster hosts", "ipcnet", "dmesg 2000 cluster:"):
                    print("    [%s] %s:\n%s" % (who, cmd, x.run(cmd)), flush=True)
        need("%s, the leader of two, removed" % name, "removed" in out, out)
        log = lead.run("dmesg 2000 cluster:")
        check("%s handed the lead to %s before its own removal, as its log says" % (name, rest),
              re.search(r"asked to remove this host, the leader: the lead handed to node \d+ first", log) is not None,
              log)
        check("%s leads alone, one host and one voter" % rest,
              ipct.wait_for(lambda: re.search(r"leader %s, applied \d+, 1 hosts, 1 voters" % rest, other.run("cluster")),
                            20, 1))
        check("%s drops %s" % (rest, name),
              ipct.wait_for(lambda: not re.search(r"^\s+%s\s" % name, other.run("ipcnet"), re.M), 20, 1))
        out = other.run("cluster invite %s %s %s" % (name, ip(HOSTS.index(name)), key_of(lead)))
        check("%s's key refused for good, even invited again" % name, "removed" in out and "nos1-" not in out, out)
    try:
        scenario()
    except subprocess.SubprocessError as e:
        check("nosctl cluster command completed", False, e)
    except Stop as e:
        print("cluster-test: stopped at \"%s\": the rest stands on it" % e, flush=True)
    finally:
        for i in range(n):
            kill(i)
        hub.close()
        text = "".join(open(l, errors="replace").read() for l in logs if os.path.exists(l))
        check("nothing panicked", "PANIC" not in text)
        if args.keep or FAILED:
            print("cluster-test: logs in %s" % tmp)
        else:
            shutil.rmtree(tmp, ignore_errors=True)
    print("cluster-test: %s" % ("FAILED: " + "; ".join(FAILED) if FAILED else "passed"))
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
