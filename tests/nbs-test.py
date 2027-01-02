#!/usr/bin/env python3
"""NBS between real kernels (plans/nbs.md, N5 to N7): three nos on a LAN of
tests/hub.py's, each with ipcnet.ko, cluster.ko, nbs-mds.ko and nbs-cs.ko
and a pool disk of three partitions -- the cluster registry made first, so
that the hosts trust each other, then an NBS cluster of its members, then
what it stores, then a volume's bytes through the chunk servers.

- `nbs` on a host in no NBS cluster says so, and the `nbs` provider's
  status through the bus; the init on a made through the bus, as the panel
  makes it (`mgmt call nbs init`) -- a its leader and one voter; a second
  init refused, at the shell and through the bus;
- b added from a -- offered the cluster, its incarnation made there -- and c
  from b, a member that does not lead (the command handed to the leader),
  as a job through the bus (`mgmt start nbs host_add`): three members,
  three voters, one leader, as every host says; an add asked again answered
  with the same incarnation;
- a commit, through the majority: an entry's answer comes only once it is
  committed and applied, and `nbs host remove nosuch`'s refusal is one;
- what is stored (N6): no volume before three hosts have a device; a pool's
  partitions in `disks`, each its GUID its id; a device added by its id or
  by its name, the pool's disk itself refused for having no id, a device
  added again the same one, and c's copy of a's partition -- a disk moved
  between servers -- refused; every host saying the same of the chunk
  servers and their room. A volume made, made again the same, refused with
  another size, grown, refused smaller, refused past the room or with a
  name that is none, made from b for c; the room filled to its last slot
  and given back by a delete; c's second device added through the bus, its
  first drained, what it holds counted against the room its host has left,
  drained again from a through the bus naming c -- the same device -- and
  refused naming a host it is not on; the provider's devices, every host's
  and their states; the `nbs` provider answering through
  the bus as the command does; the state's digest taken at the same entry
  on every host, the same, the leader's held to it; every host's log
  compacted into a snapshot (`compact=`);
- the chunk servers (N7): every host's cs takes its devices in, formatting
  them; a device with something else on it refused, and taken with `wipe`;
  a volume written to its three replicas and read back -- across a chunk's
  end, from the writer's host and read-only from the others -- flushed, its
  chunks open on every cs, then closed; a writer on another host refused,
  then forced: its fences refuse the old writer's writes and reads; a host
  booted again with its data, its fence and its open marks; a cs slow, not
  silent (N11) -- c's pool throttled by QEMU, a writer stopped that opened
  32 chunks, seconds of closes queued at c -- left in its set, the leader's
  look answered ahead of its queue; a snapshot of a
  volume its writer writes (N10c2) -- asked on another host, refused,
  naming the writer's; asked on the writer's host, a member that need not
  lead, its session (`nbs io`'s, driven by the snapshot's command while it
  pauses) paused for it and the snapshot taken; the writer writing on, its
  chunk copied up first; the volume as written since, the snapshot as the
  volume was; clones and images (N10d) -- a volume cloned refused, the
  snapshot cloned and read on a third host as it is, written there, its
  chunk copied up and the snapshot as it was; the clone made an image,
  written refused, cloned, deleted under its clone, whose write then takes
  the chunk in place; all of them deleted; the volumes deleted, and every cs gives its
  chunks -- the one a snapshot shared and the one copied up among them --
  and its fence back; a host's nbs-cs unloaded -- a request to it bounced
  and said at once -- and loaded again, serving;
- repair (N9): a volume written, c killed -- the leader's controller has its
  cs down; the volume's health through the bus `degraded`, each of its
  chunks at two replicas, `ok` again once c is back; NBS's alerts through
  the bus saying, the worst first, fewer than three hosts with room -- no
  repair -- c's chunk server out and chunks at two replicas, and none of
  them once c is back -- the volume written
  past it, c booted again: its cs up, joined in
  its own place, every chunk at three replicas again, and c's own replica
  holding the write made while it was gone, which its join's copy took;
- the leader killed: the other two elect one of themselves and commit; the
  killed host booted again, back from its snapshot and log -- three voters
  again, every host agreeing on the leader and on what is stored;
- the leader cut off from the other two by the hub: they elect one of
  themselves and commit, while the one cut off commits nothing; healed, it
  follows the new leader;
- a host's log lost -- its mds unloaded, `raft/` removed, its member file
  and `begun` mark kept, loaded again: its member not started as the one it
  was, and saying so (V1a);
- a host's state lost -- its mds unloaded, its folder removed, loaded again:
  the leader says that host's mds has no member of its incarnation; an add
  of it refused, its old member being the cluster's; a replace -- a job
  through the bus, as the panel asks it -- takes it back as a new member,
  the old incarnation removed for good, sent the state as a snapshot;
- a fourth host, d, and one of the four lost for good (N9f): d joins every
  set the lost one was in, in its place, and reads a volume from its own
  replica; the lost host removed through the bus -- three members again;
- a member removed: two members left; its old incarnation refused when it is
  added again, since it never lost its state; its chunk server kept, taking
  no new chunks, and so a volume refused;
- recover (V1a): refused while the majority answers; one of the two
  members left killed for good, and the other -- once it follows no leader
  -- told what it does, a name not the cluster's refused, then made the one
  voter, the lost one removed: leading alone, committing;
- nothing panicked.

    tests/nbs-test.py                  arm64: HVF on an Apple Silicon Mac, TCG otherwise
    tests/nbs-test.py --arch x86_64    KVM where the host has it, from nos-test.iso
    tests/nbs-test.py --keep           keep the logs and images
    tests/nbs-test.py --arch x86_64 --phase ha    managed cold restart after an observed power cut
    tests/nbs-test.py --phase plain    three hosts only: an NBS made with encrypt=no, toggled live,
                                       payload watched on the hub in cleartext and back in TLS

Needs a built tree: nos-arm64.img, or for x86-64 an ISO whose command line
has the UDP shell (`make nos-test.iso TEST_ISO_ARGS=udpshell=9100`), and
out/<arch>/modules/{ipcnet,cluster,nbs-mds,nbs-cs}.ko.
"""

import argparse
import hashlib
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
SHELL_PORT = ipct.SHELL_PORT
HUB_BASE = 47900
FAILED = []
MODULES = ("ipcnet", "cluster", "nbs-mds", "nbs-cs", "nbsload")
# Each host's pool: a sparse GPT disk of three partitions of 300 MiB
POOL_MB = 1024
PART_SECTORS = 300 * 2048
POOL_PARTS = tuple((2048 + i * PART_SECTORS, 2048 + (i + 1) * PART_SECTORS - 1) for i in range(3))
# The log's bytes past its snapshot before nbs-mds compacts it (`compact=`):
# few, so that the log is compacted during the test -- a member started
# again reads its state back from a snapshot, and one added is sent it
COMPACT = 4096
# The leader's scrub's pace here (N9e): a chunk a second, so that it looks at
# every chunk of the test's volumes while the test runs.
SCRUB_S = 1
# How long the leader takes a silent cs for out, its places for others' to
# take (N9f): the least nbs-mds takes, so that a host lost for good is
# replaced while the test runs. With three hosts nothing can take a place
# -- a set's three are on three hosts -- and a host back comes back into its
# own.
OUT_S = 10
# A fourth host, booted late (N9f): one of four lost for good, its places
# are d's.
LATE = "d"
ALL = HOSTS + [LATE]
CHUNK_MIB = 4
# A slow cs (N11, N12c): c's pool held to this many operations a second
# while a writer opens this many chunks and stops -- fences, open marks and
# closes queued at c's device, each write slower there than the client's
# 0.5 s of silence.
BURST_IOPS = 20
BURST_CHUNKS = 16
SILENT_S = 0.5


def part_slots(sectors):
    """The 4 MiB slots a device of `sectors` gives its chunk server, after
    what the cs keeps at its start (nbscs's format.rs): a slot for its
    superblock and fences, then its table of slots -- 64 bytes a slot of the
    device, each copy rounded up to pages of 64 -- twice, rounded up to
    slots."""
    slot = CHUNK_MIB << 20
    every = sectors * 512 // slot
    records = -(-every // 64) * 64
    return every - (1 + -(-2 * records * 64 // slot))


class Stop(Exception):
    """A step the rest of the test stands on failed."""


class PlainDone(Exception):
    """`--phase plain` finished: on to `finally` and the summary."""


def check(name, ok, detail=""):
    if not pt.check(name, ok, detail):
        FAILED.append(name)
    return ok


def need(name, ok, detail=""):
    """`check`, and the test stopped there should it fail."""
    if not check(name, ok, detail):
        raise Stop(name)


def rootfs(tmp, arch, name, cluster, retire=False, ha=False, staging=False):
    """A root for host `name`: the three modules, and hosts.toml naming this
    host alone, in a cluster of its own until it joins one."""
    rootdir = os.path.join(tmp, "root-" + name)
    os.makedirs(os.path.join(rootdir, "etc", "ipc"))
    for m in MODULES + (("vnet", "hv", "rdb", "control") if retire else ()):
        ko = pt.module_path(arch, m)
        if not os.path.exists(ko):
            sys.exit("no %s -- build the tree first" % ko)
        shutil.copy(ko, os.path.join(rootdir, m + ".ko"))
    with open(os.path.join(rootdir, "etc", "ipc", "hosts.toml"), "w") as f:
        f.write('# nbs-test.py\nname = "%s"\ncluster = "%s"\npeers = []\n' % (name, cluster))
    with open(os.path.join(rootdir, "etc", "rc"), "w") as f:
        f.write("# nbs-test.py\ninsmod /ipcnet.ko\nipcnet start\ninsmod /cluster.ko\n"
                "insmod /nbs-mds.ko compact=%d scrub=%d out_after=%d\ninsmod /nbs-cs.ko\n"
                % (COMPACT, SCRUB_S, OUT_S))
        if retire:
            f.write("insmod /vnet.ko\ninsmod /hv.ko\nhv on\ninsmod /rdb.ko\ninsmod /control.ko\n")
    if retire:
        with open(os.path.join(rootdir, "source.raw"), "wb") as f:
            f.write(bytes([0x61]) * 510 + bytes([0x55, 0xaa]))
            f.truncate(4 << 20)
    if ha and name in ("a", "b", "d"):
        # A tiny long-mode guest with a heartbeat on COM1. Its execution
        # can be checked independently on both sides of the power cut.
        guest = load("hvb", "hvboot-test.py").pulse_guest()
        with open(os.path.join(rootdir, "pulse"), "wb") as f:
            f.write(guest)
        folder = os.path.join(rootdir, "vms", "compute" if name == "d" else "ha")
        if not (staging and name == "b"):
            os.makedirs(folder)
            with open(os.path.join(folder, "vm.toml"), "w") as f:
                if name == "d":
                    f.write('kernel = "/pulse"\nmemory = 128\ncpus = 1\nnet = false\nuuid = "' + COMPUTE_UUID + '"\n')
                else:
                    suffix = ', "seed.iso:ro"' if staging else ""
                    f.write('kernel = "/pulse"\nmemory = 128\ncpus = 1\ndisks = ["nbs:disk1"' + suffix + ']\n'
                        'net = true\nnetwork = "vnet:service"\nuuid = "' + HA_UUID + '"\n')
            if staging and name == "a":
                with open(os.path.join(folder, "seed.iso"), "wb") as f:
                    f.write(bytes(range(256)) * 256)
    image = os.path.join(tmp, "root-%s.img" % name)
    subprocess.run([os.path.join(ROOT, "scripts", "mkrootfs.sh"), image, "64", rootdir, "1024"], cwd=ROOT, check=True,
                   stdout=subprocess.DEVNULL)
    return image


def pool(tmp, name, guids):
    """Host `name`'s pool disk: three partitions, the i-th's unique GUID
    guids[i]."""
    path = os.path.join(tmp, "pool-%s.img" % name)
    pt.gpt_image(path, size_mb=POOL_MB, parts=POOL_PARTS, unique=lambda i: guids[i].bytes_le,
                 disk_guid=uuid.uuid4().bytes_le, marked=False)
    return path


def scribble(path, part):
    """Something that is not NBS's on partition `part` of pool `path`: the
    magic of an ext filesystem's superblock, 1 KiB in."""
    with open(path, "r+b") as f:
        f.seek(POOL_PARTS[part][0] * 512 + 1024 + 56)
        f.write(b"\x53\xef")


def cs_of(sh):
    """`nbscs` on `sh`: (state, held, open, fenced) and its devices' lines,
    each (device, id, MiB, free MiB, lost, what) -- None for a cs with no
    number yet."""
    out = sh.run("nbscs")
    m = re.search(r"^nbscs: cs \d+ -- (.*?): (\d+) chunks held, (\d+) open, (\d+) volumes fenced", out, re.M)
    if not m:
        return None
    devs = re.findall(r"^\s+device (\d+)\s+(\S+)\s+(\d+) MiB, (\d+) MiB free, (\d+) slots lost, (\w+)$", out, re.M)
    return ((m.group(1), int(m.group(2)), int(m.group(3)), int(m.group(4))),
            [(int(d), i, int(mib), int(free), int(lost), what) for d, i, mib, free, lost, what in devs])


def chunks_of(sh):
    """`nbscs chunks` on `sh`: (chunk, incarnation, state, volume,
    generation) each."""
    return [(int(c), int(i), s, int(v), int(g)) for c, i, s, v, g in
            re.findall(r"^\s+chunk (\d+)\.(\d+) (\w+) volume (\d+) generation (\d+) device \d+$",
                       sh.run("nbscs chunks"), re.M)]


def fences_of(sh):
    """`nbscs fences` on `sh`: {volume: generation}."""
    return {int(v): int(g) for v, g in re.findall(r"^\s+volume (\d+) fenced at generation (\d+)$",
                                                  sh.run("nbscs fences"), re.M)}


# How long a cs may take to take a device in, or to give back what the
# metadata no longer has: it asks its mds every 5 s, and every 30 s
CS_S = 45


def disks(sh):
    """`disks` as {id: name}, and the names of the devices with no id."""
    by_id, bare = {}, []
    for line in sh.run("disks").splitlines():
        w = line.split()
        if len(w) < 2 or "sectors" not in w:
            continue
        if w[-1].startswith(("part:", "disk:")):
            by_id[w[-1]] = w[0]
        else:
            bare.append(w[0])
    return by_id, bare


def same(shells, cmd):
    """`cmd`'s output if every host of `shells` gives the same, else None."""
    outs = [s.run(cmd).rstrip() for s in shells]
    return outs[0] if len(set(outs)) == 1 else None


def stored_alike(shells):
    """Every host of `shells` says the same of the volumes and of the chunk
    servers."""
    return same(shells, "nbs volumes") is not None and same(shells, "nbs cs") is not None


# How long a member that does not lead may take to apply what its leader
# has: a heartbeat, and the test's own round trips. The host a change is
# typed at is answered only once it has applied it too, and is read at once.
APPLIED_S = 10


def eventually(sh, cmd, ok):
    """`cmd`'s output on `sh` once `ok` holds of it, or the last one."""
    end = time.time() + APPLIED_S
    while True:
        out = sh.run(cmd)
        if ok(out) or time.time() >= end:
            return out
        time.sleep(0.3)


def said_by_one(shells, cmd, ok):
    """The first of `shells` whose `cmd` output `ok` holds of, and that
    output -- polled until one does, or the first's last one."""
    end = time.time() + APPLIED_S
    while True:
        outs = [(s, s.run(cmd)) for s in shells]
        for s, out in outs:
            if ok(out):
                return s, out
        if time.time() >= end:
            return outs[0]
        time.sleep(0.3)


def alike(shells, cmd, ok):
    """`cmd`'s output once every host of `shells` gives the same and `ok`
    holds of it, or None."""
    end = time.time() + APPLIED_S
    while True:
        view = same(shells, cmd)
        if view is not None and ok(view):
            return view
        if time.time() >= end:
            return None
        time.sleep(0.3)


def digest(sh):
    """`nbs`'s newest digest of the state: (entry, its digest's start, the
    leader's held to it, too old to)."""
    m = re.search(r"digest at entry (\d+): ([0-9a-f]+)\.\.\. -- (\d+) of the leader's held to it, (\d+) too old to",
                  sh.run("nbs"))
    return (int(m.group(1)), m.group(2), int(m.group(3)), int(m.group(4))) if m else None


def same_digest(shells):
    """Every host of `shells` took its newest digest at the same entry, the
    same one, and has held a digest of the leader's to its own."""
    d = [digest(s) for s in shells]
    return all(x is not None and x[2] >= 1 for x in d) and len({(x[0], x[1]) for x in d}) == 1


def compacted(sh):
    """Whether the member's log on `sh` has a snapshot."""
    return re.search(r"\bsnap\.[0-9a-f]{16}(?!\.tmp)\b", sh.run("ls /nbs/mds/raft")) is not None


def health(sh):
    """`nbs status`'s counts of how far from three the chunks are (N9): at
    three replicas, at two, at one, being copied, the joins, the cs's down
    and out."""
    m = re.search(r"chunks at three replicas (\d+), at two (\d+), at one (\d+) -- (\d+) being copied, by "
                  r"(\d+) joins; cs's down (\d+), out (\d+)", sh.run("nbs status"))
    return tuple(int(g) for g in m.groups()) if m else None


def whole(sh):
    """Every chunk at three replicas, none being copied, no cs down or out."""
    h = health(sh)
    return h is not None and h[0] > 0 and h[1:] == (0, 0, 0, 0, 0, 0)


def nbs_log(sh):
    """NBS's file log on `sh`'s host, whole, what is queued written first:
    the metadata's history as its member applied it -- a replica taken out,
    a join done -- and what its cs and clients met (docs/logs.md)."""
    sh.run("logs sync")
    return sh.run("cat /logs/nbs.log")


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


def num(v):
    """A whole number as the bus writes one: a number, or past 2^53 -- an
    incarnation, 64 random bits -- its digits in a string, kept exact
    (mgmtwire's SAFE_INT); None for anything else."""
    if isinstance(v, int) and not isinstance(v, bool):
        return v
    return int(v) if isinstance(v, str) and v.isdigit() else None


def job_ok(out, method):
    """Whether `job_done`'s answer is `method`'s, ended ok."""
    return out is not None and re.search(r"^job \d+ %s done ok" % re.escape(method), out, re.M) is not None


def key_of(sh):
    m = re.search(r"\b([0-9a-f]{64})\b", sh.run("ipcnet id"))
    return m.group(1) if m else None


def token_of(out):
    m = re.search(r"cluster join (nos1-[0-9a-f]+)", out)
    return m.group(1) if m else None


def status(sh):
    """`nbs` as a dict: member, role, leader, members, voters -- None for a
    host with no member."""
    m = re.search(r"^nbs: \S+ \(\w+\) -- member (\d+), (\w+), term (\d+), leader (\S+), applied (\d+), (\d+) members, "
                  r"(\d+) voters, (\d+) learners", sh.run("nbs"), re.M)
    if not m:
        return None
    return {"member": int(m.group(1)), "role": m.group(2), "term": int(m.group(3)),
            "leader": None if m.group(4) == "none" else m.group(4), "applied": int(m.group(5)),
            "members": int(m.group(6)), "voters": int(m.group(7)), "learners": int(m.group(8))}


def members(sh):
    """`nbs hosts` as (host, incarnation, vote) each."""
    return re.findall(r"^\s+(\S+)\s+member (\d+)\s+(\w+)", sh.run("nbs hosts"), re.M)


def leader_of(sh):
    s = status(sh)
    return s["leader"] if s else None


def agreed(shells, count):
    """Every host of `shells` follows one leader, and has `count` members,
    every one a voter."""
    st = [status(s) for s in shells]
    return all(x is not None and x["leader"] is not None and x["members"] == count and x["voters"] == count
               for x in st) and len({x["leader"] for x in st}) == 1


def commits(sh):
    """Whether an entry asked of `sh` is committed and applied: a refusal is
    the metadata's answer, given only once its entry is."""
    return "no member of that host" in sh.run("nbs host remove nosuch")


def plain_phase(a, b, c, sh, hub, ids):
    """NBS traffic encryption off from `nbs init ... encrypt=no`, on again by
    `nbs encrypt yes` and off again by `set_encrypt` through the bus -- with
    NBS's bytes read back as written each time and a run of 0x5a watched on
    hub.py's switch: seen there while encryption is off, never while it is on.
    Control links stay TLS throughout (ipcnet's `plain links` counts the four
    bulk links alone)."""
    needle = b"\x5a" * 256

    def bulk_ok(plain):
        def one(x):
            st = x.run("ipcnet")
            if (", bulk %s" % ("plain" if plain else "sealed")) not in st:
                return False
            lines = re.findall(r"^\s+[abc]\s+.*$", st, re.M)
            return len(lines) == 2 and all("-- up " in l
                                          and l.rstrip().endswith("plain links %d" % (4 if plain else 0))
                                          for l in lines)
        return all(one(x) for x in sh)

    def status_enc(on):
        return all("nbs: traffic encryption %s" % ("on" if on else "off") in x.run("nbs status") for x in sh)

    def write_read(offset, name):
        w = a.run("nbs io write clear %d 65536 0x5a" % offset)
        r = a.run("nbs io read clear %d 65536" % offset)
        return check(name, "65536 bytes of 0x5a written at %d of clear" % offset in w and "from a: 0x5ax65536" in r,
                     (w, r[-300:]))

    out = a.run("cluster init test")
    need("plain: the registry made on a", "made" in out, out)
    for i, host in ((1, "b"), (2, "c")):
        out = a.run("cluster invite %s %s %s" % (host, hubmod.Hub.ip(i), key_of(sh[i])))
        m = re.search(r"(nos1-[0-9a-f]+)", out)
        need("plain: a invites %s" % host, m is not None, out)
        out = sh[i].run("cluster join %s" % m.group(1))
        need("plain: %s joins the registry" % host, "joined as node" in out, out)
    need("plain: every host up to every other", ipct.wait_for(lambda: all(
        ipct.peer_up(sh[i], peer) for i in range(3) for peer in HOSTS if peer != HOSTS[i]), 60, 1))

    out = a.run("nbs init store encrypt=no")
    need("plain: nbs init store encrypt=no makes the cluster unencrypted", "NBS cluster store made" in out
         and "traffic encryption off" in out, out)
    for host in ("b", "c"):
        out = a.run("nbs host add %s" % host)
        need("plain: %s added to NBS" % host, "is member" in out, out)
    need("plain: three members, three voters, one leader", ipct.wait_for(lambda: agreed(sh, 3), 60, 1))

    for i, h in enumerate(HOSTS):
        out = sh[i].run("nbs devices add %s" % ids[h][0])
        need("plain: %s's first partition its cs's device" % h, "device " in out and " in the metadata" in out, out)

    def cs_serving_one(x):
        g = cs_of(x)
        return g is not None and g[0][0] == "serving" and len(g[1]) == 1 and g[1][0][5] == "active"

    need("plain: every cs serving its one device", ipct.wait_for(lambda: all(cs_serving_one(x) for x in sh), CS_S, 1),
         [x.run("nbscs") for x in sh])
    need("plain: every member's nbs status says encryption off", ipct.wait_for(lambda: status_enc(False), 30, 1),
         [x.run("nbs status") for x in sh])
    for i, x in enumerate(sh):
        js = json_of(x.run("mgmt call nbs status"))
        check("plain: %s's bus status says encrypt false" % HOSTS[i], js is not None and js.get("encrypt") is False, js)
    need("plain: all four bulk links cleartext between every pair of hosts",
         ipct.wait_for(lambda: bulk_ok(True), 60, 1), [x.run("ipcnet") for x in sh])

    out = a.run("nbs volume create clear 16")
    need("plain: volume clear made", re.search(r"volume clear \(\d+\), 16 MiB", out) is not None, out)
    write_read(0, "plain: a first write/read over cleartext bulk links")
    check("plain: flushed and every chunk at three replicas", "flushed" in a.run("nbs io flush clear")
          and ipct.wait_for(lambda: whole(a), 60, 1), a.run("nbs status"))

    w0 = hub.watch(needle)
    for k in range(1, 5):
        write_read(k * 65536, "plain: write/read %d over cleartext links" % k)
    got = hub.watched(w0)
    hub.unwatch(w0)
    check("plain: the run of 0x5a seen on the hub between VMs while encryption is off", got > 0, got)

    out = a.run("nbs encrypt yes")
    need("plain: nbs encrypt yes accepted", "traffic encryption on" in out, out)
    need("plain: nbs status on all hosts says encryption on", ipct.wait_for(lambda: status_enc(True), 30, 1))
    need("plain: bulk links back in TLS records, plain links 0 on every peer",
         ipct.wait_for(lambda: bulk_ok(False), 60, 1), [x.run("ipcnet") for x in sh])
    w1 = hub.watch(needle)
    for k in range(3):
        write_read((5 + k) * 65536, "plain: write/read %d once encrypted" % (5 + k))
    got = hub.watched(w1)
    hub.unwatch(w1)
    check("plain: none of the 0x5a run on the hub once encryption is back on", got == 0, got)

    out = c.run('mgmt call nbs set_encrypt {"encrypt":false}')
    js = json_of(out)
    need("plain: set_encrypt false through the bus on a host not leading", js is not None and js.get("encrypt") is False, out)
    need("plain: encryption off seen on every member after set_encrypt", ipct.wait_for(lambda: status_enc(False), 30, 1))
    need("plain: cleartext bulk links back after set_encrypt", ipct.wait_for(lambda: bulk_ok(True), 60, 1),
         [x.run("ipcnet") for x in sh])
    w2 = hub.watch(needle)
    for k in range(3):
        write_read((9 + k) * 65536, "plain: write/read %d over cleartext again" % (9 + k))
    got = hub.watched(w2)
    hub.unwatch(w2)
    check("plain: the 0x5a run back on the hub after the second switch off", got > 0, got)

    a.run("logs sync")
    nbslog = a.run("tail /logs/nbs.log 400")
    check("plain: SetEncrypt's history in /logs/nbs.log",
          "traffic encryption off" in nbslog and "traffic encryption on" in nbslog, nbslog[-2000:])
    check("plain: every chunk at three replicas at the end", ipct.wait_for(lambda: whole(a), 90, 2), a.run("nbs status"))


HA_UUID = "14000000-0000-4000-8000-0123456789ab"


COMPUTE_UUID = "15000000-0000-4000-8000-0123456789ab"


def compute_phase(a, b, d, call, inventory, route):
    """Use a pinned control group without a replica on the execution host."""
    reg = inventory("cluster")
    node = next(h["node"] for h in reg["hosts"] if h["name"] == "d")
    need("compute has no local database", not call(d, "rdb", "list")["databases"][0]["member"])
    d.run("rmmod rdb")
    q = dict(group_id=route["group_id"])
    need("foreign group refused", "error" in call(d, "vmctl", "control", dict(group_id="a1"*16), include_error=True))
    via = call(d, "vmctl", "control", q)
    need("compute reaches a confirmed remote member", via and via["node"] == node and
         via["via"] in ("a", "b", "c") and via["group_id"] == q["group_id"], via)
    name = "compute"
    row = call(d, "vm", "get", dict(name=name))
    doc = dict(name=name, host="d", node=node, cluster=reg["cluster_id"], uuid=COMPUTE_UUID, restart="here",
               config_sha256=row["config_sha256"], limit=dict(cpus=2, memory_mib=512), cpus=1, memory_mib=128)
    req = dict(route, vm=name)
    placed = call(a, "rdb", "placement", dict(req, action="adopt", power="running", expected=0,
                  value=json.dumps(doc, separators=(",", ":"))))
    need("compute-only owner reserved", placed and placed["matched"], placed)
    identity = dict(q, name=name, uuid=COMPUTE_UUID)
    need("remote binding acknowledged", call(d, "vmctl", "bind", dict(identity, expected=placed["revision"])))
    sizing = call(a, "control", "schedule", dict(q, cpus=1, memory_mib=64))
    need("scheduler includes compute peer without RDB", sizing and any(
        c["host"] == "d" and c["reserved_mib"] == 128 for c in sizing["candidates"]), sizing)
    need("controller starts disabled", call(d, "control", "status")["enabled"] is False)
    for host in (a, d):
        need("enable native worker", call(host, "control", "enable", q)["enabled"])
    def state():
        return (call(d, "vm", "get", dict(name=name)) or {}).get("vm", {}).get("state")
    need("running without local RDB", ipct.wait_for(lambda: state() == "running", 30, 0.3))
    stopped = call(a, "rdb", "placement", dict(req, action="power", expected=placed["revision"], power="stopped"))
    rev = stopped["revision"]
    need("remote stop", ipct.wait_for(lambda: state() == "off", 60, 0.5))
    observed = call(d, "control", "status")
    need("compute executes both jobs over a pinned route", observed["controller_epoch"] and
         observed["submitted"] == 2 and observed["via"] in ("a", "b", "c"), observed)
    need("second controller standby", call(b, "control", "enable", q)["enabled"])
    need("first controller steps down", not call(a, "control", "disable", q)["enabled"])
    need("new controller epoch observed by agent", ipct.wait_for(lambda:
         (call(d, "control", "status") or {}).get("controller_epoch", 0) > observed["controller_epoch"], 60, 1))
    for host in (d, b):
        need("disable native worker", not call(host, "control", "disable", q)["enabled"])
    need("controller lease released", ipct.wait_for(lambda:
         (call(a, "rdb", "get", dict(route, key="leases/nosctl-controller")) or {}).get("entries") == [], 30, 0.5))
    need("remote quiescence", call(d, "vmctl", "quiesce", dict(identity, expected=rev)))
    need("remote budget released", call(a, "rdb", "placement", dict(req, action="release", expected=rev)))
    need("remote release acknowledged", call(d, "vmctl", "unbind", identity))


def managed_phase(a, b, c, call, inventory, route, fence, planned, d):
    """Cold restart with an independent, persistent power interlock."""
    enc = lambda v: json.dumps(v, separators=(",", ":"))
    reg = inventory("cluster")
    nodes = {h["name"]: h["node"] for h in reg["hosts"]}
    need("service network", call(a, "vnet", "network_create", dict(name="service", subnet="10.99.0.0/24")))
    port = call(a, "vnet", "attach", dict(uuid=HA_UUID, network="service"))
    need("original VNet port", port and port["generation"], port)
    disk = call(a, "nbs", "volume", dict(name="disk1", confirmed=True))
    limits = dict(cpus=2, memory_mib=512)
    raw = call(a, "vm", "config_get", dict(name="ha"))["text"]
    digest = hashlib.sha256(raw.encode()).hexdigest()
    staging = planned == "standby"
    need("configured hosts match the expected digest", all(
        call(peer, "vm", "get", dict(name="ha"))["config_sha256"] == digest for peer in ([a] if staging else [a, b])))
    doc = dict(name="ha", host="a", node=nodes["a"], standby="b", standby_id=nodes["b"],
               cluster=reg["cluster_id"], uuid=HA_UUID, restart="anywhere", limit=limits,
               config_sha256=digest,
               standby_limit=limits, cpus=1, memory_mib=128, nbs=inventory("nbs")["group_id"],
               volumes=[dict(name="disk1", volume=disk["volume"])], vnet=inventory("vnet")["group_id"],
               port=dict(id=port["port"], vni=port["vni"], generation=port["generation"]))
    req = dict(route, vm="ha")
    if staging:
        seed = call(a, "vmctl", "seed_digest", dict(name="ha", uuid=HA_UUID))
        need("seed digest verified", seed["seed_sha256"] == hashlib.sha256(bytes(range(256)) * 256).hexdigest())
        doc.update(prepare=True, seed_sha256=seed["seed_sha256"])
    if planned == "live":
        doc = {k: v for k, v in doc.items() if k not in
               ("standby", "standby_limit", "standby_id", "nbs", "volumes", "vnet", "port")}
        doc["restart"] = "here"
        placed = call(c, "rdb", "placement", dict(req, action="adopt", power="running", expected=0, value=enc(doc)))
        ident = dict(name="ha", uuid=HA_UUID, group_id=route["group_id"])
        need("binding for live transfer", call(a, "vmctl", "bind", dict(ident, expected=placed["revision"])))
        lease = call(b, "rdb", "lease", dict(route, action="grant", lease="nosctl-controller", owner="live-test", ttl=600))
        permit = dict(ident, start=True, expected=placed["revision"], attempt=0, controller_epoch=lease["epoch"])
        need("live source runs", job_ok(job_done(a, a.run("mgmt start vmctl power " + enc(permit))), "vmctl.power"))
        def check_disk_inbox(host):
            boxes = host.run("ipc boxes")
            # One NBS root here. Its reply queue must leave room for
            # fifteen more plus the existing listener and control mailboxes.
            limits = [int(size) for size in re.findall(
                r"(?m)^\s*\d+\.\d+\s+hv\s+\S+\s+\d+/\d+\s+\d+/(\d+)", boxes)]
            disk = 3584 * 1024
            need("guest inbox leaves room for sixteen disks", limits.count(disk) == 1
                 and sum(limits) + 15 * disk <= 64 << 20, boxes)
        check_disk_inbox(a)
        start = call(a, "nbs", "volume", dict(name="disk1", confirmed=True))
        check = dict(name="ha", host="d", expected_uuid=HA_UUID)
        need("managed source and receiver agree", call(a, "vm", "migrate_check", check))
        def reserve(move_id, rev):
            target = dict(doc, host="d", node=nodes["d"], last_move=move_id, previous_decision=rev)
            return call(b, "rdb", "placement", dict(req, action="move", value=enc(target), expected=rev, move_id=move_id))
        first = reserve(701, placed["revision"])
        need("a prepared move freezes conflicting power", "error" in call(b, "rdb", "placement",
             dict(req, action="power", power="stopped", expected=first["revision"]), include_error=True))
        need("an idle destination cannot confirm the handover", "error" in call(d, "vmctl", "settle",
             dict(ident, expected=first["revision"], move_id=701), include_error=True))
        need("running source can cancel before dispatch", call(a, "vmctl", "settle", dict(ident,
             expected=first["revision"], move_id=701)))
        rev = call(b, "rdb", "get", dict(route, key="desired/ha"))["entries"][0]["modified"]
        second = reserve(702, rev)
        late = job_done(a, a.run("mgmt start vm migrate " + enc(dict(check, move_id=701))))
        need("an old transfer cannot consume the next ticket", not job_ok(late, "vm.migrate"), late)
        moved = job_done(a, a.run("mgmt start vm migrate " + enc(dict(check, move_id=702))))
        need("live transfer of managed guest", job_ok(moved, "vm.migrate"), moved)
        check_disk_inbox(d)
        end = call(b, "nbs", "volume", dict(name="disk1", confirmed=True))
        need("disk writer moved to the compute-only host", end["writer"] == "d" and
             end["generation"] > start["generation"], end)
        nic = next(v for v in inventory("vnet")["ports"] if v["id"] == port["port"])
        need("VNet followed the live guest", nic["node"] == nodes["d"] and nic["generation"] > port["generation"], nic)
        need("target settles its running VM", call(d, "vmctl", "settle", dict(ident, expected=second["revision"], move_id=702)))
        row = call(b, "rdb", "get", dict(route, key="resources/vm/ha"))["entries"][0]
        need("new owner recorded without unbinding", json.loads(row["value"])["host"] == "d")
        status = call(d, "vm", "get", dict(name="ha"))
        need("VM still running with the control marker", status.get("control_group") == route["group_id"] and
             status["vm"]["state"] == "running" and status["vm"]["uuid"] == HA_UUID, status)
        need("old owner budget released", not call(c, "rdb", "get", dict(route, key="capacity/a"))["entries"])
        return
    placed = call(c, "rdb", "placement", dict(req, action="adopt", power="running", expected=0, value=enc(doc)))
    need("one atomic placement for both nodes", placed and placed["matched"], placed)
    duplicate = dict(doc, name="alias", uuid="14000000-0000-4000-8000-0123456789ac")
    clash = call(b, "rdb", "placement", dict(route, vm="alias", action="adopt", power="stopped",
                 expected=0, value=enc(duplicate)), include_error=True)
    need("the same idle storage cannot back two placements", clash and "error" in clash, clash)
    rev = placed["revision"]
    identity = dict(name="ha", uuid=HA_UUID, group_id=route["group_id"])
    if staging:
        need("seal primary first", call(a, "vmctl", "bind", dict(identity, expected=rev)))
        need("unassigned host cannot receive standby", "error" in call(c, "vmctl", "standby_prepare",
             dict(identity, expected=rev), include_error=True))
        for _ in range(2):
            staged = call(b, "vmctl", "standby_prepare", dict(identity, expected=rev), include_error=True)
            need("idempotent sealed standby preparation", staged and "error" not in staged, staged)
        need("standby seed identical", call(b, "vmctl", "seed_digest", dict(name="ha", uuid=HA_UUID)) == seed)
    else:
        need("edit between preflight and bind", call(b, "vm", "config_set", dict(name="ha", text=raw + "# edited\n")))
        changed = call(b, "vmctl", "bind", dict(identity, expected=rev), include_error=True)
        need("standby rejects a changed vm.toml", changed and "changed since admission" in str(changed), changed)
        need("restore the admitted configuration", call(b, "vm", "config_set", dict(name="ha", text=raw)))
    for peer in [a, b]:
        need("binding durable before first start", call(peer, "vmctl", "bind", dict(identity, expected=rev)))
        out = peer.run("hv start ha")
        need("ordinary start refuses a managed VM", "managed VM" in out, out)
    lease = call(b, "rdb", "lease", dict(route, action="grant", lease="nosctl-controller", owner="ha-test", ttl=600))
    need("controller claim", lease and lease["epoch"], lease)
    epoch = lease["epoch"]

    def power(peer, version, attempt=0):
        params = dict(identity, start=True, expected=version, attempt=attempt, controller_epoch=epoch)
        return job_done(peer, peer.run("mgmt start vmctl power " + enc(params)))

    def running(peer):
        row = call(peer, "vm", "get", dict(name="ha")) or {}
        vm = row.get("vm", {})
        return vm.get("state") == "running" and vm.get("console_bytes", 0) > 0

    def volume():
        return call(b, "nbs", "volume", dict(name="disk1", confirmed=True)) or {}

    need("primary power job", job_ok(power(a, rev), "vmctl.power"))
    need("primary runs the guest heartbeat", ipct.wait_for(lambda: running(a), 30, 0.3))
    prior = volume()
    need("initial writer", prior.get("writer") == "a", prior)
    early = power(b, rev)
    need("standby cannot start on the primary decision", early and not job_ok(early, "vmctl.power"), early)
    need("only the current owner executes before fencing", running(a) and not running(b))
    if planned is True:
        move = dict(req, expected=rev, action="relocate", uuid=HA_UUID, host="b", power="running")
        need("relocation of a running VM refused", "error" in call(b, "rdb", "placement", move, include_error=True))
        decision = call(c, "rdb", "placement", dict(req, expected=rev, action="power", power="stopped"))
        stop = decision["revision"]
        params = dict(identity, start=False, expected=stop, attempt=0, controller_epoch=epoch)
        need("stop the original VM", job_ok(job_done(a, a.run("mgmt start vmctl power " + enc(params))), "vmctl.power"))
        need("writer released", ipct.wait_for(lambda: volume().get("writer", "missing") is None, 30, 0.3))
        move["expected"] = stop
        need("source quiesced", call(a, "vmctl", "quiesce", dict(identity, expected=stop)))
        need("both acknowledgements required", "error" in call(c, "rdb", "placement", move, include_error=True))
        need("target quiesced", call(b, "vmctl", "quiesce", dict(identity, expected=stop)))
        need("other target refused", "error" in call(c, "rdb", "placement", dict(move, host="c"), include_error=True))
        moved = call(c, "rdb", "placement", move)
        need("new decision committed", moved and moved["matched"], moved)
        need("late replay rejected", "error" in call(b, "rdb", "placement", move, include_error=True))
        need("no old writer proof", call(b, "rdb", "get", dict(route, key="writers/ha"))["entries"] == [])
        need("planned receipt", call(b, "rdb", "get", dict(route, key="relocations/ha"))["entries"][0]["value"] == HA_UUID)
        need("old permit rejected", not job_ok(power(a, rev), "vmctl.power"))
        need("restart on prepared standby", job_ok(power(b, moved["revision"]), "vmctl.power"))
        need("only new owner running", ipct.wait_for(lambda: running(b) and not running(a), 30, 0.3))
        now = volume()
        need("writer generation advanced", now["writer"] == "b" and now["generation"] > prior["generation"], now)
        newport = next(v for v in inventory("vnet")["ports"] if v["id"] == port["port"])
        need("planned VNet handoff", newport["node"] == nodes["b"] and newport["generation"] > port["generation"], newport)
        return
    fence(False)
    need("surviving majority", ipct.wait_for(lambda: (call(b, "rdb", "status", dict(name="control")) or {})
         .get("confirmed") and inventory("cluster").get("confirmed"), 90, 1))
    # Return the original host first, without transferring ownership.
    fence(True)
    need("primary rejoins control", ipct.wait_for(lambda: ipct.peer_up(a, "b") and
         (call(a, "rdb", "status", dict(name="control")) or {}).get("confirmed"), 90, 1))
    need("primary storage restored", ipct.wait_for(lambda: volume().get("health") == "ok" and
         all((call(a, p, "inventory") or {}).get("confirmed") for p in ["nbs", "vnet"]), 180, 1))
    old = call(a, "rdb", "get", dict(route, key="attempts/ha"))["entries"][0]
    need("old writer still attached", volume().get("writer") == "a")
    # A host name, VM and volume alone do not prove which attachment
    # survived the crash. Model a permit persisted for another session.
    saved = call(a, "rdb", "get", dict(route, key="writers/ha"))["entries"][0]["value"]
    need("permit records the writer fingerprint", prior["writer_stamp"] in saved, saved)
    wrong = saved.replace(prior["writer_stamp"], "0" * 64)

    def permit(receipts, attempt):
        grant = call(c, "rdb", "placement", dict(req, action="permit", start=True, expected=rev, host="a",
                     controller_epoch=epoch, attempt=attempt, uuid=HA_UUID, writers=receipts))
        need("test permit committed", grant and grant["matched"], grant)
        return grant["revision"]

    attempt = permit(wrong, old["modified"])
    rejected = power(a, rev, attempt)
    need("same owner rejects an unrelated writer without consuming an attempt",
         rejected and not job_ok(rejected, "vmctl.power") and not running(a)
         and volume()["generation"] == prior["generation"], rejected)
    restored = permit(saved, attempt)
    need("same owner recovers its own prior session", job_ok(power(a, rev, restored), "vmctl.power")
         and ipct.wait_for(lambda: running(a), 30, 0.3))
    now = volume()
    need("new primary generation and session", now["generation"] > prior["generation"]
         and now["writer_stamp"] != prior["writer_stamp"] and not running(b), now)
    prior = now
    for entry in call(c, "rdb", "status", dict(name="control"))["hosts"]:
        if entry["host"] in ("a", "b"):
            blocked = call(c, "rdb", "member_remove", dict(route, host=entry["host"], member=entry["member"]),
                           include_error=True)
            need("cannot remove placement member " + entry["host"], "release managed VMs" in str(blocked), blocked)
    fence(False)
    need("surviving majority again", ipct.wait_for(lambda: (call(b, "rdb", "status", dict(name="control")) or {})
         .get("confirmed") and inventory("cluster").get("confirmed"), 90, 1))
    frozen = call(b, "rdb", "placement", dict(req, expected=rev, controller_epoch=epoch, action="freeze"))
    need("replicated freeze", frozen and frozen["matched"], frozen)
    stale = call(c, "rdb", "placement", dict(req, expected=rev, controller_epoch=epoch, action="transfer",
                 proof="obsolete"), include_error=True)
    need("late proof is refused", stale and "error" in stale, stale)
    transferred = call(c, "rdb", "placement", dict(req, expected=frozen["revision"], controller_epoch=epoch,
                       action="transfer", proof="qemu-exited"))
    need("one new owner epoch", transferred and transferred["revision"] > rev, transferred)
    need("volume recovered on surviving copies", ipct.wait_for(lambda: volume().get("health") == "ok", 180, 2))
    outcome = power(b, transferred["revision"])
    need("standby runs the guest heartbeat", job_ok(outcome, "vmctl.power") and ipct.wait_for(lambda: running(b), 30, 0.3), outcome)
    now = volume()
    need("NBS writer generation advanced", now.get("writer") == "b" and
         now["generation"] > prior["generation"], now)
    moved = next(v for v in inventory("vnet")["ports"] if v["id"] == port["port"])
    need("VNet binding advanced", moved["node"] == nodes["b"] and moved["generation"] > port["generation"], moved)
    fence(True)
    need("returning owner catches up", ipct.wait_for(lambda: ipct.peer_up(a, "b") and
         (call(a, "rdb", "status", dict(name="control")) or {}).get("confirmed"), 90, 1))
    stale = power(a, rev)
    need("stale boot blocked after reboot", stale and not job_ok(stale, "vmctl.power"), stale)
    need("persistent seal and a single running instance", "managed VM" in a.run("hv start ha")
         and not running(a) and running(b))


def retire_phase(shells, ids, fence=None, planned=False):
    """Retire the initial leader while its data still needs three replicas."""
    a, b, c, d = shells
    token = token_of(a.run("cluster invite d %s %s" % (hubmod.Hub.ip(3), key_of(d))))
    need("d joins the registry", token and "joined as node" in d.run("cluster join %s" % token))
    need("four IPC peers", ipct.wait_for(lambda: all(ipct.peer_up(x, "d") for x in shells[:3]), 60, 1))
    need("four storage members", "d is member" in a.run("nbs host add d") and
         ipct.wait_for(lambda: agreed(shells, 4), 60, 1))
    need("storage on d", "in the metadata" in d.run("nbs devices add " + ids["d"][0]))
    need("VNet on a", "fabric made" in a.run("vnet init fabric"))
    for name in "bcd":
        out = a.run("vnet host add " + name)
        need("VNet on " + name, "member" in out, out)

    def call(host, provider, method, params=None, *, include_error=False):
        cmd = "mgmt call " + provider + " " + method
        if params:
            cmd += " " + json.dumps(params, separators=(",", ":"))
        result = json_of(host.run(cmd))
        if result and "error" in result and not include_error:
            return None
        return result

    def inventory(provider):
        return call(b, provider, "inventory") or {}

    def stable(provider, count):
        view = inventory(provider)
        return view.get("stable") and view.get("confirmed") and len(view.get("hosts", [])) == count

    for p in ("cluster", "vnet", "nbs"):
        need("confirmed " + p, ipct.wait_for(lambda: stable(p, 4), 60, 1))
    # Import from a real file and ensure a second import cannot acquire it.
    group = inventory("nbs")["group_id"]
    body = json.dumps(dict(group_id=group, name="base", **{"from": "/source.raw"}), separators=(",", ":"))
    result = job_done(b, b.run("mgmt start vm image " + body))
    need("guarded image import finished", job_ok(result, "vm.image"), result)
    image = call(b, "nbs", "volume", dict(name="base", confirmed=True))
    need("image frozen", image and image["kind"] == "image", image)
    conflict = job_done(c, c.run("mgmt start vm image " + body))
    check("second import refused", conflict and not job_ok(conflict, "vm.image"), conflict)
    need("image identity unchanged", image["volume"] == call(b, "nbs", "volume", dict(name="base", confirmed=True))["volume"])

    made = call(a, "rdb", "init", dict(name="control"))
    need("control RDB initialized", made)
    route = dict(name="control", group_id=made["group_id"])
    for peer in "bc":
        params = json.dumps(dict(route, host=peer), separators=(",", ":"))
        joined = job_done(a, a.run("mgmt start rdb member_add " + params))
        need("added RDB member " + peer, job_ok(joined, "rdb.member_add"), joined)
    def rdb_status(shell):
        return call(shell, "rdb", "status", dict(name="control")) or {}
    need("three active RDB voters", ipct.wait_for(lambda: all(
        len(rdb_status(h).get("hosts", [])) == 3 and rdb_status(h).get("stable") for h in shells[:3]), 60, 1))
    if fence:
        compute_phase(a, b, d, call, inventory, route)
        return managed_phase(a, b, c, call, inventory, route, fence, planned, d)
    write = dict(route, key="user/owner", value="b", expected=0)
    wrote = call(c, "rdb", "put", write)
    need("RDB write through follower", wrote and wrote.get("changed") == 1, wrote)
    stale = call(a, "rdb", "put", write, include_error=True)
    check("stale CAS refused on a second member", stale and stale.get("error", {}).get("code") == "conflict", stale)
    saved = call(b, "rdb", "get", dict(route, key="user/owner"))
    need("linearizable read on another member", saved and saved["entries"][0]["value"] == "b", saved)
    # Three independent clients race through different members. The shell
    # round trip and the virtual disks are deliberately included in timing.
    from concurrent.futures import ThreadPoolExecutor
    import threading
    gate = threading.Barrier(3, timeout=30)
    rounds = 40

    def race(index):
        outcomes = []
        for turn in range(rounds):
            gate.wait()
            start = time.monotonic()
            result = call(shells[index], "rdb", "put", dict(route, key="user/race/%d" % turn,
                          value=str(index), expected=0), include_error=True)
            outcomes.append((result, time.monotonic() - start))
        return outcomes

    started = time.monotonic()
    with ThreadPoolExecutor(max_workers=3) as pool:
        raced = list(pool.map(race, range(3)))
    elapsed = time.monotonic() - started
    times = sorted(t * 1000 for client in raced for _, t in client)
    winners = {}
    for turn, replies in enumerate(zip(*raced)):
        won = [i for i, (r, _) in enumerate(replies) if r and r.get("changed") == 1]
        conflicts = sum(1 for r, _ in replies if r and r.get("error", {}).get("code") == "conflict")
        need("exactly one RDB winner in round %d" % turn, len(won) == 1 and conflicts == 2, replies)
        winners["user/race/%d" % turn] = str(won[0])
    print("RDB load: %d attempts in %.2fs, %.1f/s, p50 %.2fms p95 %.2fms p99 %.2fms" %
          (len(times), elapsed, len(times) / elapsed, *(times[(p * len(times) + 99) // 100 - 1] for p in (50, 95, 99))))
    for idx, shell in enumerate(shells[:3]):
        got = {}
        cursor = {}
        while True:
            page = call(shell, "rdb", "scan", dict(route, prefix="user/race/", limit=5, **cursor))
            need("RDB read page on %d" % idx, page and page.get("entries"), page)
            got.update((e["key"], e["value"]) for e in page["entries"])
            if not page["more"]:
                break
            cursor = dict(after=page["entries"][-1]["key"], revision=page["revision"])
        need("all RDB winners visible on %d" % idx, got == winners, got)
    worker = dict(route, lease="worker", owner="tester")
    granted = call(c, "rdb", "lease", dict(worker, action="grant", ttl=120))
    need("lease granted through follower", granted and granted.get("epoch") == granted.get("revision", 0) > 0, granted)
    old = next(m["member"] for m in rdb_status(b)["hosts"] if m["host"] == "a")
    need("remove original RDB leader", ipct.wait_for(lambda: call(b, "rdb", "member_remove",
         dict(route, host="a", member=old)) or len(rdb_status(b).get("hosts", [])) == 2, 60, 1))
    need("RDB converges on two voters", ipct.wait_for(lambda: rdb_status(c).get("stable")
         and len(rdb_status(c).get("hosts", [])) == 2, 60, 1))
    after = call(c, "rdb", "get", dict(route, key="user/owner"))
    check("RDB history survives leadership transfer", after and after["entries"] == saved["entries"]
          and after["revision"] > saved["revision"], after)
    renewed = call(b, "rdb", "lease", dict(worker, action="renew", ttl=2, expected=granted["revision"]))
    need("new leader renews the same epoch", renewed and renewed.get("epoch") == granted["epoch"]
         and renewed.get("revision", 0) > granted["revision"], renewed)
    stale = call(c, "rdb", "lease", dict(worker, action="revoke", expected=granted["revision"]), include_error=True)
    check("stale revoke refused on surviving voter", stale and stale.get("error", {}).get("code") == "conflict", stale)
    def expired(shell):
        page = call(shell, "rdb", "watch", dict(route, prefix="leases/", after=granted["revision"])) or {}
        batches = page.get("batches", [])
        return len(batches) == 2 and batches[0]["revision"] == renewed["revision"] and [
            b["changes"] for b in batches] == [[dict(key="leases/worker", deleted=d)] for d in (False, True)]
    need("renewal and committed expiry visible on both voters",
         ipct.wait_for(lambda: expired(b) and expired(c), 30, 0.3))


    view = inventory("cluster")
    host = next(h for h in view["hosts"] if h["name"] == "a")
    ticket = dict(host="a", node=host["node"], ticket=234123, retire=False)
    request = dict(ticket, key=host["key"], cluster_id=view["cluster_id"])
    out = a.run('mgmt call vm drain {"ticket":234123}')
    check("VM admission cannot be sealed before maintenance", "mgmt: conflict" in out, out)
    need("registry hold", call(b, "cluster", "drain", request))
    need("VM admission shut", call(a, "vm", "drain", dict(ticket=ticket["ticket"])))
    check("new VM refused", "draining" in a.run("hv create blocked /missing mem=64"))
    for p in ("vnet", "nbs"):
        view = inventory(p)
        member = next(h["member"] for h in view["hosts"] if h["host"] == "a")
        spec = dict(ticket, group_id=view["group_id"], member=member)
        need(p + " admission shut", call(b, p, "drain", spec))
        need(p + " evacuation confirmed", ipct.wait_for(lambda: any(
            h["evacuated"] and h["host"] == "a" for h in inventory(p).get("holds", [])), 200, 1))
        spec["retire"] = True
        need(p + " safe leader transfer", ipct.wait_for(lambda: call(b, p, "drain", spec)
             or stable(p, 3), 60, 1))
        need(p + " stable after removal", ipct.wait_for(lambda: stable(p, 3), 60, 1))
    request["retire"] = True
    need("registry transfer", ipct.wait_for(lambda: call(b, "cluster", "drain", request)
         or stable("cluster", 3), 60, 1))
    need("registry quorum", ipct.wait_for(lambda: stable("cluster", 3), 60, 1))
    check("retired original node number", any(t["node"] == ticket["node"] for t in inventory("cluster")["retired"]))
    vol = call(b, "nbs", "volume", dict(name="disk1", confirmed=True))
    check("volume healthy on surviving hosts", vol and vol["health"] == "ok" and
          sorted(h["host"] for h in vol["replicas"]) == list("bcd"), vol)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--arch", choices=["x86_64", "aarch64"], default="aarch64")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--tcg", action="store_true", help="use emulation even when an accelerator is available")
    ap.add_argument("--phase", choices=["all", "plain", "retire", "ha", "relocate", "live", "standby"], default="all")
    ap.add_argument("--iso", default=os.path.join(ROOT, "nos-test.iso"),
                    help="x86-64: an ISO whose command line has udpshell=%d" % SHELL_PORT)
    args = ap.parse_args()
    accel = "tcg" if args.tcg else ipct.accel_of(args.arch)
    if args.arch == "x86_64" and not os.path.exists(args.iso):
        sys.exit("no %s -- make nos-test.iso TEST_ISO_ARGS=udpshell=%d" % (args.iso, SHELL_PORT))
    tmp = tempfile.mkdtemp(prefix="nos-nbs-")
    print("nbs-test: %s, %s, scratch in %s" % (args.arch, accel, tmp), flush=True)
    ip = hubmod.Hub.ip
    ha = args.phase in ("ha", "relocate", "live", "standby")
    retiring = args.phase == "retire" or ha
    if retiring and args.arch != "x86_64":
        sys.exit("retirement checks use hv.ko on x86_64")
    images = [rootfs(tmp, args.arch, h, os.urandom(16).hex(), retiring, ha, args.phase == "standby") for h in ALL]
    guids = {h: [uuid.uuid4() for _ in POOL_PARTS] for h in ALL}
    # c's third partition a copy of a's first, as if a's disk were moved to c
    guids["c"][2] = guids["a"][0]
    ids = {h: ["part:%s" % g for g in guids[h]] for h in ALL}
    pools = [pool(tmp, h, guids[h]) for h in ALL]
    # a's second partition with a filesystem's magic on it: refused as a
    # device until wiped
    scribble(pools[0], 1)
    n = len(HOSTS)
    hub = hubmod.Hub(len(ALL), HUB_BASE + (800 if retiring else 0), shell_port=SHELL_PORT).start()
    procs, logs = [None] * len(ALL), []

    def qmp(i):
        return os.path.join(tmp, "qmp-%s.sock" % ALL[i])

    def boot(i):
        log = os.path.join(tmp, "serial-%s-%d.log" % (ALL[i], len(logs)))
        logs.append(log)
        if os.path.exists(qmp(i)):
            os.remove(qmp(i))
        procs[i] = subprocess.Popen(ipct.qemu(args.arch, accel, images[i], log, hub, i, args.iso, disks=[pools[i]],
                                              monitor=qmp(i)),
                                    cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return log

    def kill(i):
        if procs[i]:
            pt.kill(procs[i])
            procs[i] = None
        hub.acked.discard(i)

    def addressed(i):
        ok = ipct.wait_for(lambda: i in hub.acked, 60)
        time.sleep(1)
        return ok

    try:
        # On small CI runners, simultaneous TCG cold starts can starve
        # the early scheduler self-test. Bring up the HA guests one at
        # a time, keeping all four live throughout the handover.
        boot_logs = [] if ha else [boot(i) for i in range(n)]
        for i in range(n):
            if ha:
                boot_logs.append(boot(i))
            if not check("%s boots" % HOSTS[i], pt.wait_log(boot_logs[i], "boot: complete", 300)):
                return 1
        for i in range(n):
            check("%s asks the hub for its address" % HOSTS[i], ipct.wait_for(lambda: i in hub.acked, 60))
        time.sleep(1)
        sh = [ipct.Shell(hub.shell(i)) for i in range(n)]
        a, b, c = sh

        if args.phase == "plain":
            plain_phase(a, b, c, sh, hub, ids)
            raise PlainDone

        # -- the registry: the hosts that trust each other --
        out = a.run("cluster init test")
        need("the registry made on a", "made" in out, out)
        for i, host in ((1, "b"), (2, "c")):
            out = a.run("cluster invite %s %s %s" % (host, ip(i), key_of(sh[i])))
            token = token_of(out)
            need("a invites %s" % host, token is not None, out)
            out = sh[i].run("cluster join %s" % token)
            need("%s joins the registry" % host, "joined as node" in out, out)
        everyone = [(x, y) for x in sh for y in HOSTS if y != HOSTS[sh.index(x)]]
        need("every host up to every other", ipct.wait_for(lambda: all(ipct.peer_up(x, y) for x, y in everyone), 60, 1))

        # -- an NBS cluster of a, then b and c added --
        out = a.run("nbs")
        check("a, in no NBS cluster yet, says so", "in no NBS cluster" in out, out)
        js = json_of(a.run("mgmt call nbs status"))
        check("and through the bus: no member, and none stopped",
              js == {"member": False, "encrypt": True, "stopped": None}, js)
        # Made through the bus, as the panel makes it
        out = a.run('mgmt call nbs init {"name":"store"}')
        js = json_of(out)
        need("a makes the NBS cluster through the bus: its name, its id, a and its member answered",
             js is not None and js.get("cluster") == "store" and re.fullmatch(r"[0-9a-f]{32}", js.get("id") or "")
             and js.get("host") == "a" and num(js.get("member")) is not None, out)
        need("a leads it, its one member and voter",
             ipct.wait_for(lambda: (status(a) or {}).get("leader") == "a" and status(a)["voters"] == 1, 10, 0.5))
        js = json_of(a.run("mgmt call nbs status"))
        check("NBS traffic encryption on by default, said by the member and the bus",
              js is not None and js.get("encrypt") is True and "nbs: traffic encryption on" in a.run("nbs status"), js)
        out = a.run("nbs init again")
        check("a second init refused", "member of an NBS cluster already" in out, out)
        out = a.run('mgmt call nbs init {"name":"again"}')
        check("and through the bus: a conflict, said", "mgmt: conflict" in out
              and "member of an NBS cluster already" in out, out)
        out = a.run("nbs host add b")
        m = re.search(r"b is member (\d+)", out)
        need("b added from a, offered the cluster", m is not None, out)
        b_member = int(m.group(1))
        need("b holds the log: two members, as b itself says",
             ipct.wait_for(lambda: (status(b) or {}).get("members") == 2, 30, 1))
        out = job_done(b, b.run('mgmt start nbs host_add {"host":"c"}'))
        js = json_of(out)
        need("c added from b, a member that does not lead -- a job through the bus, as the panel adds it",
             job_ok(out, "nbs.host_add") and js is not None and js.get("host") == "c"
             and num(js.get("member")) is not None, out)
        need("three members, three voters, one leader, as every host says", ipct.wait_for(lambda: agreed(sh, 3), 60, 1))
        out = a.run("nbs host add b")
        check("b added again: the same incarnation", ("b is member %d" % b_member) in out, out)
        out = b.run("nbs init other")
        check("an init on a member refused", "member of an NBS cluster already" in out, out)
        check("a commit through the majority", commits(c))

        # -- what is stored (N6): each host's chunk server and its devices, the volumes --
        out = a.run("nbs cs")
        check("no chunk server has a device yet", "no chunk server has a device yet" in out, out)
        out = a.run("nbs volume create early 8")
        check("a volume before any device refused: fewer than three hosts take new chunks",
              "fewer than three hosts take new chunks" in out, out)
        found = [disks(x) for x in sh]
        for i, h in enumerate(HOSTS):
            check("%s's pool: its three partitions in disks, each its GUID its id" % h,
                  all(d in found[i][0] for d in ids[h]), found[i])
        need("every host's pool found", all(ids[h][0] in found[i][0] and ids[h][1] in found[i][0]
                                            for i, h in enumerate(HOSTS)))
        pool_disk = found[0][0][ids["a"][0]][:-1]
        out = a.run("nbs devices add %s" % pool_disk)
        check("a's pool disk itself refused: no id finds it again", pool_disk in found[0][1] and "has no id" in out,
              out)
        room = part_slots(PART_SECTORS) * CHUNK_MIB
        dev = {}
        for i, h, word in ((0, "a", ids["a"][0]), (1, "b", found[1][0][ids["b"][0]]), (2, "c", ids["c"][0])):
            out = sh[i].run("nbs devices add %s" % word)
            m = re.search(r"device %s of this host's chunk server, (\d+) MiB -- device (\d+) in the metadata"
                          % re.escape(ids[h][0]), out)
            need("%s's first partition its chunk server's device, %d MiB%s" % (h, room, "" if i != 1 else ", by name"),
                 m is not None and int(m.group(1)) == room, out)
            dev[h] = int(m.group(2))
            if i == 1:
                out = a.run("nbs volume create early 8")
                check("with two hosts' devices, still too few", "fewer than three hosts take new chunks" in out, out)
        out = a.run("nbs devices add %s" % ids["a"][0])
        check("a's device added again: the same device", ("device %d in the metadata" % dev["a"]) in out, out)
        out = c.run("nbs devices add %s" % ids["c"][2])
        check("c's copy of a's partition -- a disk moved between servers -- refused", "another host's" in out, out)
        view = alike(sh, "nbs cs", lambda v: len(re.findall(r"^\s+[abc]\s+0 MiB of %d MiB reserved, %d MiB free, "
                                                              r"1 devices$" % (room, room), v, re.M)) == 3)
        check("every host says the same of the chunk servers: three of %d MiB each, nothing reserved" % room,
              view is not None)

        out = a.run("nbs volume create disk1 64")
        m = re.search(r"volume disk1 \((\d+)\), 64 MiB", out)
        need("a volume of 64 MiB made", m is not None, out)
        vol1 = int(m.group(1))
        if retiring:
            need("d boots", pt.wait_log(boot(3), "boot: complete", 300) and addressed(3))
            sh.append(ipct.Shell(hub.shell(3)))
            def fence(restore):
                if restore:
                    need("original owner boots with its old disk",
                         pt.wait_log(boot(0), "boot: complete", 300) and addressed(0))
                else:
                    process = procs[0]
                    kill(0)
                    need("power fence witnessed by the hypervisor", process.poll() is not None)
            retire_phase(sh, ids, fence if ha else None, args.phase if args.phase in ("live","standby") else args.phase == "relocate")
            raise PlainDone
        out = b.run("nbs volume create disk1 64")
        check("made again with the same size: the same volume", ("volume disk1 (%d)" % vol1) in out, out)
        out = b.run("nbs volume create disk1 128")
        check("the same name with another size refused", "of another size" in out, out)
        out = eventually(c, "nbs volume disk1", lambda o: "16 chunks" in o)
        check("its 16 chunks, its own host a, detached", "64 MiB, 16 chunks of 4 MiB, its own host a, detached" in out,
              out)
        check("every chunk on all three hosts", "replicas, chunks a host: a 16, b 16, c 16" in out, out)
        out = c.run("nbs volume resize disk1 100")
        check("grown to 100 MiB", "is 100 MiB now" in out, out)
        out = c.run("nbs volume disk1")
        check("read at once where it was typed: 25 chunks now, on all three hosts",
              "25 chunks" in out and "a 25, b 25, c 25" in out, out)
        out = eventually(a, "nbs volume disk1", lambda o: "25 chunks" in o)
        check("and on a", "25 chunks" in out and "a 25, b 25, c 25" in out, out)
        out = a.run("nbs volume resize disk1 80")
        check("made smaller refused", "never made smaller" in out, out)
        out = a.run("nbs volume create huge 1T")
        check("a volume past the room refused", "not room for its chunks on three hosts" in out, out)
        out = a.run("nbs volume create Disk 4")
        check("a name that is no volume's refused", "not a volume's name" in out, out)
        out = a.run("nbs volume create disk3 4 host=nosuch")
        check("a host that is no member refused", "no member of the NBS cluster" in out, out)
        out = b.run("nbs volume create disk2 40 host=c")
        need("a volume of c's made from b", re.search(r"volume disk2 \(\d+\), 40 MiB", out) is not None, out)
        out = b.run("nbs volume disk2")
        check("read at once where it was typed: its own host c, its chunks on all three",
              "its own host c" in out and "a 10, b 10, c 10" in out, out)
        taken = 35 * CHUNK_MIB
        held = r"^\s+[abc]\s+%d MiB of %d MiB reserved, %d MiB free" % (taken, room, room - taken)
        out = b.run("nbs cs")
        check("and its room taken, as b says at once: %d MiB of each host's, %d MiB free" % (taken, room - taken),
              len(re.findall(held, out, re.M)) == 3, out)
        view = alike(sh, "nbs cs", lambda v: len(re.findall(held, v, re.M)) == 3)
        check("every host says %d MiB of each host's taken, %d MiB free" % (taken, room - taken), view is not None)
        out = a.run("nbs volume create fill %d" % (room - taken))
        check("a volume of all the room left made", "volume fill (" in out, out)
        out = a.run("nbs volume create more 4")
        check("and then not a chunk more: not room, three hosts full", "not room for its chunks on three hosts" in out,
              out)
        out = b.run("nbs volume delete fill")
        check("the volume deleted", "deleted" in out, out)
        out = b.run("nbs volume delete fill")
        check("deleted again: gone already", "gone already" in out, out)
        out = a.run("nbs volume create more 4")
        check("its room given back", "volume more (" in out, out)

        js = json_of(c.run('mgmt call nbs device_add {"device":"%s"}' % ids["c"][1]))
        check("c's second partition a device too, added through the bus",
              js is not None and js.get("id") == ids["c"][1] and js.get("size") == room << 20
              and js.get("wiped") is False and isinstance(js.get("device"), int), js)
        out = c.run("nbs devices drain %s" % ids["c"][0])
        check("c's first drained", "takes no new chunks" in out, out)
        out = c.run("nbs cs")
        taken = 36 * CHUNK_MIB
        check("c's room its second device's, what its first holds counted against it",
              re.search(r"^\s+c\s+%d MiB of %d MiB reserved, %d MiB free, 2 devices$" % (taken, room, room - taken),
                        out, re.M) is not None
              and re.search(r"device %d\s+%s\s+\d+ MiB draining" % (dev["c"], re.escape(ids["c"][0])), out) is not None,
              out)
        js = json_of(a.run('mgmt call nbs device_drain {"device":"%s","host":"c"}' % ids["c"][0]))
        check("drained again from a through the bus, c named its host: the same device",
              js is not None and js.get("device") == dev["c"] and js.get("id") == ids["c"][0], js)
        out = a.run('mgmt call nbs device_drain {"device":"%s","host":"b"}' % ids["c"][0])
        check("and of a host it is not on: not found", "mgmt: not_found" in out, out)
        js = json_of(b.run("mgmt call nbs devices"))
        got = sorted((d.get("host"), d.get("id"), d.get("size"), d.get("state")) for d in (js or {}).get("devices", []))
        want = sorted([("a", ids["a"][0], room << 20, "active"), ("b", ids["b"][0], room << 20, "active"),
                       ("c", ids["c"][0], room << 20, "draining"), ("c", ids["c"][1], room << 20, "active")])
        check("the provider's devices through the bus, on b: every host's, c's first draining", got == want, js)

        js = json_of(b.run('mgmt call nbs volume {"name":"disk1"}'))
        check("the provider's volume, through the bus, as the command says it",
              js is not None and js.get("chunks") == 25 and js.get("host") == "a"
              and sorted((r["host"], r["chunks"]) for r in js.get("replicas", [])) == [("a", 25), ("b", 25), ("c", 25)],
              js)
        js = json_of(c.run('mgmt call nbs volume_create {"name":"api1","size_mib":8}'))
        check("a volume made through the bus", js is not None and isinstance(js.get("volume"), int), js)
        out = eventually(a, "nbs volume api1", lambda o: "2 chunks" in o)
        check("and there on a, c its own host", "8 MiB, 2 chunks of 4 MiB, its own host c" in out, out)
        out = c.run('mgmt call nbs volume_create {"name":"api1","size_mib":12}')
        check("made again through the bus with another size: a conflict", "mgmt: conflict" in out, out)

        # A name alone never authorizes image deletion. Use a disposable
        # volume on the real three-replica group, then reuse the same name.
        inv = json_of(a.run("mgmt call nbs inventory"))
        need("NBS quorum inventory", inv and inv["confirmed"] and inv["stable"], inv)
        for previous in (None, "again"):
            created = json_of(b.run('mgmt call nbs volume_create {"name":"baseguard","size_mib":4}'))
            vol = created["volume"]
            def image_delete(number):
                return b.run('mgmt call nbs image_delete {"name":"baseguard","group_id":"%s","volume":%d}' %
                             (inv["group_id"], number))
            out = image_delete(vol)
            check("a mutable volume survives image deletion", "mgmt: " in out, out)
            b.run('mgmt call nbs volume_freeze {"name":"baseguard"}')
            if previous:
                out = image_delete(old)
                check("a replacement image survives the old request", "mgmt: " in out, out)
            out = json_of(image_delete(vol))
            need("delete only the frozen volume with the confirmed ID", out and out["volume"] == vol, out)
            old = vol

        # -- the digest: every 64 entries, every member's held to the leader's --
        for k in range(1, 61):
            a.run("nbs volume create t%d 4" % k)
            b.run("nbs volume delete t%d" % k)
            if k % 5 == 0 and same_digest(sh):
                break
        need("every host took its state's digest at the same entry, the same, and held the leader's to it",
             ipct.wait_for(lambda: same_digest(sh), 30, 1))
        check("every host says the same of the volumes and the chunk servers",
              ipct.wait_for(lambda: stored_alike(sh), APPLIED_S, 0.5))
        check("every host's log compacted into a snapshot", all(compacted(x) for x in sh))

        # -- the chunk servers (N7): the devices taken in, a volume's bytes through them --
        def devices_of(x):
            return (cs_of(x) or (None, []))[1]

        def serving(i, want):
            got = cs_of(sh[i])
            return got is not None and got[0][0] == "serving" and len(got[1]) == want and \
                all(d[2] == room and d[4] == 0 for d in got[1])
        need("every host's cs takes its devices in -- formatted, %d MiB each, nothing lost -- and serves" % room,
             ipct.wait_for(lambda: all(serving(i, 2 if HOSTS[i] == "c" else 1) for i in range(n)), CS_S, 1),
             [x.run("nbscs") for x in sh])
        out = c.run("nbscs")
        check("c's first device draining, its second active",
              re.search(r"device %d\s+%s\s+%d MiB, %d MiB free, 0 slots lost, draining$"
                        % (dev["c"], re.escape(ids["c"][0]), room, room), out, re.M) is not None
              and re.search(r"%s\s+%d MiB, %d MiB free, 0 slots lost, active$" % (re.escape(ids["c"][1]), room, room),
                            out, re.M) is not None, out)
        out = a.run("nbs devices add %s" % ids["a"][1])
        check("a's second partition, a filesystem's magic on it, refused", "not NBS's" in out and "wipe" in out, out)
        out = a.run("nbs devices add %s wipe" % ids["a"][1])
        check("and taken with wipe", "in the metadata, its first pages wiped" in out, out)
        out = a.run("nbs devices add %s" % ids["a"][0])
        check("a device its cs holds, added again: the same device", ("device %d in the metadata" % dev["a"]) in out,
              out)
        check("a's cs takes the wiped device in too, formatting it",
              ipct.wait_for(lambda: serving(0, 2) and all(d[5] == "active" for d in devices_of(a)), CS_S, 1),
              a.run("nbscs"))

        # The cluster settled first: a cs the leader's controller took for
        # down as it took its devices in has its places joined again, and a
        # write under way meanwhile reaches it as a joiner
        need("every chunk at three replicas, none being copied, no cs down: the cluster settled",
             ipct.wait_for(lambda: whole(a), 60, 1), a.run("nbs status"))
        # Its records (`trace on nbs raft ipcnet`, docs/tracing.md), on every
        # host, for the writes and the flush below
        for x in sh:
            x.run("trace on nbs raft ipcnet")
        out = a.run("nbs io write disk1 0 65536 0x5a")
        m = re.search(r"65536 bytes of 0x5a written at 0 of disk1, generation (\d+): 1 chunks, to every replica in",
                      out)
        need("64 KiB written to disk1's first chunk, to its replicas: a session attached for writing on a",
             m is not None, out)
        gen1 = int(m.group(1))
        # What `nbscs` shows is what the cs's task last made of it: a second old at most
        check("every cs fences disk1 at a's generation",
              ipct.wait_for(lambda: all(fences_of(x).get(vol1) == gen1 for x in sh), 5, 0.5),
              [x.run("nbscs") + x.run("tail /logs/nbs.log 40") for x in sh])
        end = CHUNK_MIB << 20
        out = a.run("nbs io write disk1 %d 8192 0x33" % (end - 4096))
        check("8 KiB across a chunk's end: two chunks", "8192 bytes of 0x33" in out and ": 2 chunks" in out, out)
        out = a.run("nbs io read disk1 0 65536")
        check("read back on a, from its own replica", "65536 bytes at 0 of disk1, from a: 0x5ax65536" in out, out)
        out = a.run("nbs io read disk1 %d 16384" % (end - 8192))
        check("and across the chunk's end", "from a: 0x00x4096 0x33x8192 0x00x4096" in out, out)
        out = b.run("nbs io read disk1 0 65536")
        check("a read on b -- read-only, a session of its own -- refused while a writes",
              "attached for writing" in out, out)
        out = a.run("nbs io flush disk1")
        check("flushed", "nbs: disk1 flushed" in out, out)
        # What the records say of them: a's requests by their session's ids,
        # each answered; the same ids taken and answered at the other hosts'
        # chunk servers -- relayed along a write's chain, or asked of each --
        # and queued for a peer by ipcnet under that number; both rafts'
        # messages
        reqs = a.run("trace show 200 nbs_req")
        writes = set(re.findall(r"nbs_req: id=(\d+) op=write ", reqs))
        flushes = set(re.findall(r"nbs_req: id=(\d+) op=flush ", reqs))
        check("a's writes and its flush recorded as they went to the chunk servers (nbs_req)",
              len(writes) > 0 and len(flushes) > 0, reqs[-2000:])
        answers = a.run("trace show 200 nbs_ans")
        ok_ids = set(re.findall(r"nbs_ans: id=(\d+) status=ok ", answers))
        check("each answered ok at a (nbs_ans)", (writes | flushes) <= ok_ids, (sorted(writes | flushes),
                                                                              answers[-2000:]))
        taken = b.run("trace show 200 nbs_cs_req") + c.run("trace show 200 nbs_cs_req")
        done = b.run("trace show 200 nbs_cs_done") + c.run("trace show 200 nbs_cs_done")
        remote = set(re.findall(r"nbs_cs_req: id=(\d+) op=\w+ from=([1-9]\d*) ", taken))
        check("the same requests taken by b's and c's chunk servers, from another host (nbs_cs_req)",
              any(i in writes for i, _ in remote) and any(i in flushes for i, _ in remote), taken[-2000:])
        check("and answered there ok, with their time (nbs_cs_done)",
              any(re.search(r"nbs_cs_done: id=%s op=\w+ from=\d+ status=ok ns=" % i, done) for i in writes),
              done[-2000:])
        steps = "\n".join(x.run("trace show 400 nbs_cs_step") for x in sh)
        stages = ("zero_start", "zero_done", "put_start", "put_done", "write_start", "write_done",
                  "flush_start", "flush_done", "commit_start", "commit_done")
        check("the first write's zeroing, metadata commit, data and flush recorded inside the cs (nbs_cs_step)",
              all("stage=" + stage in steps for stage in stages), steps[-4000:])
        turns = "\n".join(x.run("trace show 400 nbs_turn") for x in sh)
        check("the chunk's and volume's turns recorded from their wait to their release (nbs_turn)",
              all("stage=" + stage in turns for stage in ("wait", "acquire", "release")), turns[-2000:])
        mds = a.run("trace show 200 nbs_cs_step")
        check("the mds's checks recorded from their start to their answer (nbs_cs_step)",
              all("stage=" + stage in mds for stage in ("mds_start", "mds_done")), mds[-2000:])
        queued = a.run("trace show 400 ipcnet_queue")
        check("a's requests queued for a peer by ipcnet under their ids (ipcnet_queue's reference)",
              any(re.search(r"ipcnet_queue: peer=\d+ bulk=\d reference=%s " % i, queued) for i in writes | flushes),
              queued[-2000:])
        rafts = a.run("trace show 200 raft_send") + a.run("trace show 200 raft_recv")
        check("both rafts' messages, the registry's and NBS's (raft_send, raft_recv)",
              "of=registry" in rafts and "of=nbs" in rafts, rafts[-2000:])
        for x in sh:
            x.run("trace off nbs raft ipcnet")
        out = a.run("nbs io held disk1")
        check("its two chunks open on every cs, at a's generation",
              all(re.search(r"^\s+%s\s+2 chunks of disk1 open:.*@%d" % (h, gen1), out, re.M) for h in HOSTS), out)
        out = a.run("nbs io close disk1")
        check("closed", "every chunk written here closed on its replicas" in out, out)
        out = a.run("nbs io held disk1")
        check("and none is now", all(re.search(r"^\s+%s\s+0 chunks of disk1 open:" % h, out, re.M) for h in HOSTS),
              out)

        out = b.run("nbs io write disk1 0 4096 0x77")
        check("a write on b refused while a has disk1 attached", "attached for writing on another host" in out, out)
        out = b.run("nbs io attach disk1 force")
        m = re.search(r"disk1 attached for writing here, generation (\d+)", out)
        need("b takes disk1 with force: a newer generation", m is not None and int(m.group(1)) > gen1, out)
        gen2 = int(m.group(1))
        out = b.run("nbs io write disk1 0 4096 0x77")
        check("b writes, fencing every cs at its generation", ("generation %d: 1 chunks" % gen2) in out, out)
        out = a.run("nbs io write disk1 0 4096 0x11")
        check("a's write at its older generation refused by the fences: its session failed",
              "attached elsewhere: this attach is fenced" in out, out)
        out = a.run("nbs io read disk1 0 4096")
        check("and a's read, read-only now, refused while b writes", "attached for writing" in out, out)
        out = b.run("nbs io read disk1 0 8192")
        check("b reads its write, and a's after it", "from b: 0x77x4096 0x5ax4096" in out, out)
        check("every cs fences disk1 at b's generation",
              ipct.wait_for(lambda: all(fences_of(x).get(vol1) == gen2 for x in sh), 5, 0.5),
              [x.run("nbscs") for x in sh])
        # b's chunks closed before c goes: one a writer has open on a host that
        # restarts is taken out of its set at the writer's next flush (N8)
        out = b.run("nbs io close disk1")
        check("b closes what it wrote", "every chunk written here closed on its replicas" in out, out)

        # c booted again: its cs takes its devices back as they were
        kill(2)
        need("c boots again", pt.wait_log(boot(2), "boot: complete", 300) and addressed(2))
        sh[2] = c = ipct.Shell(hub.shell(2))
        need("c back: three voters, one leader", ipct.wait_for(lambda: agreed(sh, 3), 90, 1))
        need("c's cs serving again", ipct.wait_for(lambda: serving(2, 2), CS_S, 1), c.run("nbscs"))
        check("c's fence kept: disk1 at b's generation", fences_of(c).get(vol1) == gen2, fences_of(c))
        held = [x for x in chunks_of(c) if x[3] == vol1]
        check("c's chunks of disk1 kept: the first closed at b's generation, the second at a's",
              sorted((x[2], x[4]) for x in held) == sorted([("closed", gen2), ("closed", gen1)]), held)

        # the volume deleted: every cs gives its chunks and its fence back
        out = a.run("nbs volume delete disk1")
        check("disk1 not deleted while b has it attached", "attached" in out and "deleted" not in out, out)
        out = b.run("nbs io detach disk1")
        check("b detaches it", ("disk1 detached (generation %d)" % gen2) in out, out)
        # A boot of c's past DOWN_AFTER_MS -- under TCG -- has the leader's
        # controller (N9c) take its cs down and its replicas out until its
        # joins are done, and a read takes an active replica alone
        check("c's sets whole again, as the leader's controller keeps them: every chunk at three replicas",
              ipct.wait_for(lambda: whole(a), 300, 3), [x.run("nbs status") for x in sh])
        for x in sh:
            x.run("trace on nbs")
        out = a.run("nbs replica bad 0 c")
        check("c taken down to copy its chunks again, with tracing on", "taken down" in out, out)
        check("the traced join whole again", ipct.wait_for(lambda: whole(a), 240, 3), [x.run("nbs status") for x in sh])
        copies = c.run("trace show 400 nbs_cs_step")
        check("the join's work, hash check and close recorded (nbs_cs_step)",
              all("stage=" + stage in copies for stage in ("copy_work", "copy_check_done", "copy_close_done")), copies[-4000:])
        hashes = c.run("trace show 400 nbs_cs_step")
        check("SHA-256 starts and ends recorded (nbs_cs_step)",
              all("stage=" + stage in hashes for stage in ("hash_start", "hash_done")), hashes[-4000:])
        for x in sh:
            x.run("trace off nbs")
        out = c.run("nbs io read disk1 0 8192")
        check("c's data kept: read on c, read-only now nobody writes, from its own replica",
              "from c: 0x77x4096 0x5ax4096" in out, out)
        # nbsload: the client driven by a module of its own
        a.run("insmod /nbsload.ko")
        out = a.run("nbsload disk1 verify secs=3 qd=8 span=16")
        check("nbsload verify through the client: every block read back as last written",
              re.search(r"verify: \d+ reads held to their blocks' last writes as it went, \d+ blocks read back", out)
              is not None and "WRONG" not in out and "nbsload:" not in out, out)
        # Its session named (nbsdrive's), its writes left a once, along their
        # chains (N13): a's cs, the head, and the next passed them on, and
        # none was left for the client to send directly
        chains = [re.search(r"(\d+) writes passed on along chains, (\d+) not, (\d+) answers lost", x.run("nbscs"))
                  for x in sh]
        check("nbsload's writes passed along their chains, cs to cs, none left to the client",
              all(chains) and sum(int(m.group(1)) for m in chains) > 0
              and all(int(m.group(2)) == 0 for m in chains),
              [m.group(0) if m else None for m in chains])
        # Every answer of the cs's taken by the channel: one refused -- the
        # session's mailbox full, as a stop's closes once filled it (N13b) --
        # is the cs's silence to its client
        check("no cs's answer lost: the sessions' mailboxes had room for them all",
              all(chains) and all(int(m.group(3)) == 0 for m in chains), [m.group(0) if m else None for m in chains])
        lanes = [[int(n) for n in m] for x in sh for m in re.findall(r"links (\d+)/(\d+)/(\d+)/(\d+)/(\d+)",
                                                                     x.run("ipcnet"))]
        check("nbsload's four chunks striped over all four bulk lanes",
              len(lanes) == 6 and all(any(row[lane] > 0 for row in lanes) for lane in range(1, 5)), lanes)
        # At depth 1 a write is alone, and goes to each replica directly
        # (N13c): no cs passes one on
        before = [int(m.group(1)) for m in chains if m]
        out = a.run("nbsload disk1 write secs=2 qd=1 span=8")
        written = re.search(r"(\d+) writes: \d+ IOPS", out)
        after = [re.search(r"(\d+) writes passed on along chains", x.run("nbscs")) for x in sh]
        check("nbsload at depth 1: each write alone, sent to each replica directly -- none passed on",
              written is not None and int(written.group(1)) > 0 and "nbsload:" not in out and all(after)
              and [int(m.group(1)) for m in after] == before, (out, before, [m.group(0) if m else None for m in after]))
        out = a.run("nbsload disk1 verify direct window=3m secs=3 qd=8 span=8")
        direct_after = [re.search(r"(\d+) writes passed on along chains", x.run("nbscs")) for x in sh]
        check("nbsload direct and window= override: fan-out, every block read back, none passed on",
              re.search(r"verify: \d+ reads held to their blocks' last writes as it went, \d+ blocks read back", out)
              is not None and "WRONG" not in out and "nbsload:" not in out and ", fan-out, window 3072 KiB" in out
              and all(direct_after) and [int(m.group(1)) for m in direct_after] == [int(m.group(1)) for m in after],
              (out, [m.group(0) if m else None for m in direct_after]))
        out = b.run("insmod /nbsload.ko")
        out = b.run("nbsload disk1 randread secs=2 qd=8 span=8")
        check("and reads on b, read-only", re.search(r"\d+ reads: \d+ IOPS", out) is not None and "nbsload:" not in out,
              out)

        # -- a cs slow, not silent (N11, N12c): c's pool throttled by QEMU to
        # BURST_IOPS operations a second from the writer's first write on --
        # its fence, each chunk's open mark, each close -- and a writer's
        # stop, which closes every chunk it opened on every replica at once:
        # seconds of queue at c's device. The client asks c out of the set
        # after 0.5 s; the leader's look (`Op::Ping`, 250 ms) is answered
        # whatever c's device is doing -- the cs's task never waits on it --
        # so c stays. Before N11 the look waited behind the closes, and every
        # stop of a writer that had written many chunks took the slower hosts
        # out of its sets, to be copied anew (found on the hardware); before
        # N12c it waited behind whatever request the cs was in --
        out = a.run("nbs volume create burst %d" % (BURST_CHUNKS * CHUNK_MIB))
        need("a volume of %d chunks" % BURST_CHUNKS, "nbs: volume burst" in out, out)
        # A replica taken out is a command of the metadata's: said in every
        # member's NBS log as it is applied, never held back by its limiter
        took_out = r"taken out by volume burst's writer"
        taken = len(re.findall(took_out, nbs_log(a)))
        ipct.hmp(qmp(2), "block_set_io_throttle more0 0 0 0 %d 0 0" % BURST_IOPS)
        try:
            t0 = time.time()
            outs = [a.run("nbs io write burst %d 4096 0x5b" % (k * (CHUNK_MIB << 20))) for k in range(BURST_CHUNKS)]
            wrote = time.time() - t0
            t0 = time.time()
            out = a.run("nbs io detach burst")
            took = time.time() - t0
        finally:
            ipct.hmp(qmp(2), "block_set_io_throttle more0 0 0 0 0 0 0")
        check("a writes a block into each of burst's chunks, each open on every replica", all("written at" in o for o in outs),
              [o for o in outs if "written at" not in o][:3])
        # Each write slower at c than the client waits before it asks c out:
        # c stays only where the leader's look is answered meanwhile
        check("each write slower than the client's %.1f s of silence, c's device queued: %.2f s a write"
              % (SILENT_S, wrote / BURST_CHUNKS), wrote / BURST_CHUNKS > SILENT_S)
        check("a detaches burst, every chunk closed -- their records together: %.1f s" % took, "burst detached" in out,
              out)
        log = nbs_log(a)
        check("c not taken out of burst's sets, slow as it was: the leader's look answered whatever its device did",
              len(re.findall(took_out, log)) == taken,
              [l for l in log.split("\n") if "burst" in l][-6:])
        check("burst's chunks at three replicas still", ipct.wait_for(lambda: whole(a), 30, 1),
              [x.run("nbs status") for x in sh])
        out = a.run("nbs volume delete burst")
        check("burst deleted", "deleted" in out, out)

        # -- a snapshot of a volume its writer writes (N10c2): asked on the
        # writer's host -- b's, a member that need not lead -- its session
        # paused for it; asked elsewhere, refused naming the host; the writer
        # goes on, copying its chunk up first. The snapshot and the volume
        # deleted then: the chunk they shared and the one copied up are given
        # back with disk1's, below --
        out = a.run("nbs volume create snapsrc 4")
        need("a volume to take a snapshot of", "nbs: volume snapsrc" in out, out)
        out = b.run("nbs io write snapsrc 0 8192 0x41")
        need("written on b: a session there attached for writing", "8192 bytes of 0x41 written" in out, out)
        out = a.run("nbs volume snapshot snapsrc snap1")
        check("its snapshot asked on another host refused, naming the writer's", "attached on host b" in out, out)
        out = b.run("nbs volume snapshot snapsrc snap1")
        check("asked on the writer's host: its session paused for it, and the snapshot taken",
              re.search(r"nbs: snapshot snap1 \(\d+\) of volume snapsrc", out) is not None, out)
        out = b.run("nbs io write snapsrc 4096 4096 0x42")
        check("the writer writes on: its chunk, the snapshot's too, copied up first", "4096 bytes of 0x42 written" in out,
              out)
        out = b.run("nbs io read snapsrc 0 8192")
        check("the volume as written since", "0x41x4096 0x42x4096" in out, out)
        out = b.run("nbs volume snapshot snapsrc snap1")
        check("a snapshot asked again under its name refused, said as the snapshot it is -- not done of the volume "
              "as it is now (the review of 2026-11, its question 3)", "snap1 is a snapshot already" in out, out)
        out = b.run("nbs io detach snapsrc")
        need("and let go", "snapsrc detached" in out, out)
        out = c.run("nbs io read snap1 0 8192")
        check("the snapshot as the volume was when it was taken, read on another host", "0x41x8192" in out, out)

        # -- clones and images (N10d): a volume cloned once it is an image or
        # a snapshot; a clone written copies its chunk up, its origin as it
        # was; an image read-only for good; an image deleted under a clone,
        # whose write then takes the chunk in place, another volume's on its
        # cs until then --
        out = a.run("nbs volume clone snapsrc fromvol")
        check("a volume cloned refused: a clone is of an image or a snapshot", "freeze or snapshot" in out, out)
        out = a.run("nbs volume clone snap1 sclone host=c")
        need("the snapshot cloned, for c", "a clone of snap1" in out, out)
        out = a.run("nbs volume clone snap1 sclone host=c")
        check("cloned again under its name refused, said as the volume it is", "sclone is a volume already" in out, out)
        out = a.run("nbs volumes")
        check("each said as what it is: a snapshot of its volume, a clone of its snapshot",
              re.search(r"^\s+snap1\s.*a snapshot of snapsrc", out, re.M) is not None
              and re.search(r"^\s+sclone\s.*a clone of snap1", out, re.M) is not None, out)
        out = c.run("nbs io read sclone 0 8192")
        check("the clone read on c as its snapshot: its chunks the volume's on every cs, vouched for by the mds",
              "0x41x8192" in out, out)
        out = c.run("nbs io write sclone 0 4096 0x43")
        check("the clone written on c: its chunk, shared, copied up first", "4096 bytes of 0x43 written" in out, out)
        out = c.run("nbs io read sclone 0 8192")
        check("the clone as written", "0x43x4096 0x41x4096" in out, out)
        out = b.run("nbs io read snap1 0 8192")
        check("and its snapshot as it was", "0x41x8192" in out, out)
        out = c.run("nbs io detach sclone")
        need("the clone let go", "sclone detached" in out, out)
        out = a.run("nbs volume freeze sclone")
        need("the clone made an image", "is an image now" in out, out)
        out = b.run("nbs io write sclone 0 4096 0x44")
        check("an image written refused: read-only for good", "read-only" in out, out)
        out = a.run("nbs volume clone sclone iclone")
        need("the image cloned, for a", "a clone of sclone" in out, out)
        out = a.run("nbs volume delete sclone")
        check("the image deleted under its clone", "sclone" in out and "deleted" in out, out)
        out = a.run("nbs io read iclone 0 8192")
        check("the clone reads as the image did", "0x43x4096 0x41x4096" in out, out)
        out = a.run("nbs io write iclone 0 4096 0x45")
        check("the clone written where the image's chunk is its alone now: in place",
              "4096 bytes of 0x45 written" in out, out)
        out = a.run("nbs io read iclone 0 8192")
        check("and read as written", "0x45x4096 0x41x4096" in out, out)
        out = a.run("nbs io detach iclone")
        need("the clone let go", "iclone detached" in out, out)
        for name in ("iclone", "snap1", "snapsrc"):
            out = a.run("nbs volume delete %s" % name)
            check("%s deleted" % name, name in out and "deleted" in out, out)

        out = a.run("nbs volume delete disk1")
        check("disk1 deleted", "deleted" in out, out)
        check("every cs gives its chunks and its fence back",
              ipct.wait_for(lambda: all((cs_of(x) or ((None, 1, 1, 1), []))[0][1:] == (0, 0, 0) for x in sh), CS_S, 2),
              [x.run("nbscs") for x in sh])
        check("their slots free again", all(d[3] == d[2] for x in sh for d in devices_of(x)),
              [x.run("nbscs") for x in sh])

        # c's cs unloaded: a client told at once that it is not there; loaded again, it takes its devices back
        c.run("rmmod nbs-cs")
        start = time.time()
        out = a.run("nbs io held disk2")
        took = time.time() - start
        check("c's cs unloaded: a request to it bounced and said at once (%.1f s)" % took,
              re.search(r"^\s+c\s+nbs\.cs@c is not there", out, re.M) is not None and took < 10, out)
        check("and the other hosts' answered all the same",
              all(re.search(r"^\s+%s\s+0 chunks of disk2 open:" % h, out, re.M) for h in ("a", "b")), out)
        c.run("insmod /nbs-cs.ko")
        check("c's cs loaded again: its devices opened as they were, serving",
              ipct.wait_for(lambda: serving(2, 2), CS_S, 1), c.run("nbscs"))

        # -- repair (N9): c lost and written past, then back -- the leader's
        # controller has its cs down, then up, joins it in its own place, and
        # its copy takes what it missed --
        out = a.run("nbs volume create rep 8")
        need("a volume to repair made", re.search(r"volume rep \(\d+\), 8 MiB", out) is not None, out)
        out = a.run("nbs io write rep 0 65536 0x31")
        need("written on a, to its three replicas", "65536 bytes of 0x31 written" in out and
             "to every replica in" in out, out)
        out = a.run("nbs io write rep %d 65536 0x33" % (CHUNK_MIB << 20))
        need("and its second chunk", "65536 bytes of 0x33 written" in out, out)
        # the sets moved on past those writes -- b's cs taken away and back --
        # so that c, lost next, was last active at a version after them: a
        # chunk written at the version a member was last active at may be one
        # it missed, a write on its way as it went, and is pulled whole; one
        # written before is one it held through, held to its source's by sums
        b.run("rmmod nbs-cs")
        need("b's cs gone: the leader's controller has it down",
             ipct.wait_for(lambda: sum((health(a) or (0,) * 7)[5:]) == 1, 90, 2), a.run("nbs status"))
        b.run("insmod /nbs-cs.ko")
        # c's cs, unloaded a while just now, may be joining again yet
        check("every chunk at three replicas", ipct.wait_for(lambda: whole(a), 240, 3), a.run("nbs status"))
        js = json_of(a.run('mgmt call nbs volume {"name":"rep"}'))
        check("rep's health through the bus: whole, no chunk short of three",
              js is not None and js.get("health") == "ok" and js.get("chunks_at_two") == 0
              and js.get("chunks_copying") == 0, js)
        # Two closed chunks written at the set's current version: one will be
        # changed while c is down, the other must be kept by its SHA-256 even
        # though it was written at the version c was last active at.
        out = a.run("nbs volume create edge 8")
        need("a boundary volume made", re.search(r"volume edge \(\d+\), 8 MiB", out) is not None)
        out = a.run("nbs io write edge 0 65536 0x41")
        need("its first chunk written", "65536 bytes of 0x41 written" in out)
        out = a.run("nbs io write edge %d 65536 0x43" % (CHUNK_MIB << 20))
        need("and its second", "65536 bytes of 0x43 written" in out)
        out = a.run("nbs io close edge")
        check("both boundary chunks closed before the loss", "closed on its replicas" in out, out)
        # c's NBS log as it goes: kept on its root across the boot, with the
        # joins of its first return -- what its next joins did is what
        # follows (1 MiB a file: nothing moves along meanwhile)
        joins_before = len(re.findall(r"cs: set \d+ joined: ", nbs_log(c)))
        kill(2)
        others = [sh[0], sh[1]]
        check("c gone: the leader's controller has its cs down",
              ipct.wait_for(lambda: any(sum((health(x) or (0,) * 7)[5:]) == 1 for x in others), 90, 2),
              [x.run("nbs status") for x in others])
        check("and out, %d s on (out_after=): its places for others' to take -- none can, a set's three on three "
              "hosts" % OUT_S, ipct.wait_for(lambda: any((health(x) or (0,) * 7)[6] == 1 for x in others), 60, 2),
              [x.run("nbs status") for x in others])
        out = a.run("nbs io detach rep")
        check("rep's writer detached while c is down", "detached" in out, out)
        out = a.run("nbs io detach edge")
        check("edge's writer detached while c is down", "detached" in out, out)
        out = a.run("nbs io write rep 65536 65536 0x32")
        check("written past c, to a's and b's replicas", "65536 bytes of 0x32 written" in out, out)
        out = a.run("nbs io close rep")
        check("and closed there", "closed on its replicas" in out, out)
        out = a.run("nbs io write edge 65536 65536 0x42")
        check("the first boundary chunk changed while c is down", "65536 bytes of 0x42 written" in out, out)
        out = a.run("nbs io close edge")
        check("and closed on the remaining replicas", "closed on its replicas" in out, out)
        js = json_of(a.run('mgmt call nbs volume {"name":"rep"}'))
        check("rep's health through the bus, c's replicas down: degraded, both its chunks at two replicas",
              js is not None and js.get("health") == "degraded" and js.get("chunks_at_two") == 2
              and js.get("chunks_at_one") == 0 and js.get("chunks_unreachable") == 0, js)
        js = json_of(a.run("mgmt call nbs alerts"))
        rows = (js or {}).get("alerts") or []
        kinds = [r.get("kind") for r in rows]
        # c's out by now -- the check before waited for it -- or down yet
        gone = [r.get("kind") for r in rows if r.get("host") == "c" and r.get("kind") in ("cs_down", "cs_out")]
        check("NBS's alerts through the bus, the worst first: fewer than three hosts with room -- no repair -- c's "
              "chunk server out, chunks at two replicas",
              len(gone) == 1 and "chunks_at_two" in kinds
              and any(r.get("kind") == "no_room" and r.get("count") == 2 for r in rows)
              and "ok" not in kinds and "no_leader" not in kinds and "stopped" not in kinds
              and kinds.index("no_room") < kinds.index(gone[0]) < kinds.index("chunks_at_two"), js)
        need("c boots again", pt.wait_log(boot(2), "boot: complete", 300) and addressed(2))
        sh[2] = c = ipct.Shell(hub.shell(2))
        need("c back: three voters, one leader", ipct.wait_for(lambda: agreed(sh, 3), 90, 1))
        check("c's cs up, joined in its own place, its copy done: every chunk at three replicas, none being "
              "copied, no cs down", ipct.wait_for(lambda: whole(a), 240, 3), [x.run("nbs status") for x in sh])
        js = json_of(a.run('mgmt call nbs volume {"name":"rep"}'))
        check("and rep whole again through the bus", js is not None and js.get("health") == "ok"
              and js.get("chunks_at_two") == 0 and js.get("chunks_copying") == 0, js)
        js = json_of(a.run("mgmt call nbs alerts"))
        kinds = [r.get("kind") for r in (js or {}).get("alerts") or []]
        check("and NBS's alerts say none of them: room on three hosts, no chunk server down or out, no chunk short of "
              "three, none copied",
              js is not None and not {"no_room", "cs_down", "cs_out", "chunks_at_two", "chunks_at_one",
                                      "chunks_unreachable", "copying", "no_leader", "stopped"} & set(kinds), js)
        out = a.run("nbs io detach rep")
        check("a lets rep go", "rep detached" in out, out)
        out = a.run("nbs io detach edge")
        check("a lets edge go", "edge detached" in out, out)
        out = c.run("nbs io read rep 0 131072")
        check("read on c, from its own replica: what was written while it was gone, which its join's copy took",
              "131072 bytes at 0 of rep, from c: 0x31x65536 0x32x65536" in out, out)
        out = c.run("nbs io read rep %d 65536" % (CHUNK_MIB << 20))
        check("and its second chunk, not written meanwhile, as it was",
              ("65536 bytes at %d of rep, from c: 0x33x65536" % (CHUNK_MIB << 20)) in out, out)
        out = c.run("nbs io read edge 0 131072")
        check("the changed boundary chunk read on c as written meanwhile",
              "131072 bytes at 0 of edge, from c: 0x41x65536 0x42x65536" in out, out)
        out = c.run("nbs io read edge %d 65536" % (CHUNK_MIB << 20))
        check("and the unchanged boundary chunk kept as it was",
              ("65536 bytes at %d of edge, from c: 0x43x65536" % (CHUNK_MIB << 20)) in out, out)
        # what c's copies did since it came back, each join's end in NBS's
        # log there
        ends = re.findall(r"cs: set \d+ joined: this cs is its member now(?: -- (\d+) chunks copied, (\d+) of them "
                          r"found as the source's, (\d+) bytes pulled)?", nbs_log(c))
        joined = [j for j in ends[joins_before:] if j[0]]
        copied, kept, pulled = (sum(int(j[k]) for j in joined) for k in range(3))
        check("c's copies took only what it missed: chunks written meanwhile pulled whole, the others found as "
              "its source's by SHA-256, including at the version c was last active at "
              "(%d chunks, %d found, %d bytes pulled, by %d joins)" % (copied, kept, pulled, len(joined)),
              copied == 4 and kept == 2 and pulled == 2 * (CHUNK_MIB << 20), joined)
        out = a.run("nbs volume delete rep")
        check("rep deleted", "deleted" in out, out)
        out = a.run("nbs volume delete edge")
        check("edge deleted", "deleted" in out, out)

        # -- the leader killed, and booted again --
        name = leader_of(a)
        need("a leader agreed on", name in HOSTS, name)
        li = HOSTS.index(name)
        rest = [i for i in range(n) if i != li]
        kill(li)
        need("the other two elect one of themselves",
             ipct.wait_for(lambda: all(leader_of(sh[i]) in [HOSTS[j] for j in rest] for i in rest)
                           and len({leader_of(sh[i]) for i in rest}) == 1, 30, 1))
        check("and commit, two of three", commits(sh[rest[0]]))
        need("%s boots again" % name, pt.wait_log(boot(li), "boot: complete", 300) and addressed(li))
        sh[li] = ipct.Shell(hub.shell(li))
        need("%s back from its log: three voters, one leader, as every host says" % name,
             ipct.wait_for(lambda: agreed(sh, 3), 90, 1))
        check("%s's state, back from its snapshot and its log, the others'" % name,
              ipct.wait_for(lambda: stored_alike(sh), 30, 1))
        check("%s's member the same incarnation" % name,
              any(h == name for h, _, _ in members(sh[li])) and (status(sh[li]) or {}).get("member") in
              [int(x) for h, x, _ in members(sh[rest[0]]) if h == name])

        # -- the leader cut off from the other two --
        name = leader_of(sh[rest[0]])
        need("a leader agreed on again", name in HOSTS, name)
        li = HOSTS.index(name)
        rest = [i for i in range(n) if i != li]
        for i in rest:
            hub.cut(li, i)
        need("the two cut off from %s elect one of themselves" % name,
             ipct.wait_for(lambda: all(leader_of(sh[i]) in [HOSTS[j] for j in rest] for i in rest)
                           and len({leader_of(sh[i]) for i in rest}) == 1, 40, 1))
        check("and commit", commits(sh[rest[0]]))
        check("%s, cut off, commits nothing" % name, not commits(sh[li]))
        for i in rest:
            hub.heal(li, i)
        need("healed: every host follows one leader, three voters", ipct.wait_for(lambda: agreed(sh, 3), 60, 1))

        # -- a host's state lost: its mds unloaded, its folder removed, loaded again --
        name = leader_of(a)
        fi = next(i for i in range(n) if HOSTS[i] != name)
        li = HOSTS.index(name)
        lost = HOSTS[fi]
        old = [int(x) for h, x, _ in members(sh[li]) if h == lost]
        need("%s's incarnation known" % lost, len(old) == 1, old)
        old = old[0]
        sh[fi].run("rmmod nbs-mds")
        # its log alone gone first, its member file and its begun mark kept
        # (V1a): never started as the member it was, and saying so
        sh[fi].run("rm /nbs/mds/raft")
        out = sh[fi].run("insmod /nbs-mds.ko compact=%d scrub=%d out_after=%d" % (COMPACT, SCRUB_S, OUT_S))
        check("%s's mds, its log gone beside its begun mark, not started as the member it was" % lost,
              "holds no log, and this host's member had begun one" in out, out)
        out = sh[fi].run("nbs")
        check("and says so", "did not start" in out and "holds no log" in out, out)
        js = json_of(sh[fi].run("mgmt call nbs status"))
        check("and through the bus: no member, and why", js is not None and js.get("member") is False
              and "holds no log" in (js.get("stopped") or ""), js)
        sh[fi].run("rmmod nbs-mds")
        sh[fi].run("rm /nbs/mds")
        out = sh[fi].run("insmod /nbs-mds.ko compact=%d scrub=%d out_after=%d" % (COMPACT, SCRUB_S, OUT_S))
        out = sh[fi].run("nbs")
        need("%s's mds, its folder gone, is in no NBS cluster" % lost, "in no NBS cluster" in out, out)
        check("the leader says %s's mds has no member %d" % (lost, old),
              ipct.wait_for(lambda: ("%s says its mds has no member %d" % (lost, old)) in sh[li].run("nbs"), 30, 1))
        out = sh[li].run("nbs host add %s" % lost)
        check("an add of %s refused, the cluster having it as its old member" % lost,
              "has it as member %d" % old in out and "replace" in out, out)
        out = job_done(sh[li], sh[li].run('mgmt start nbs host_replace {"host":"%s"}' % lost), 120)
        js = json_of(out)
        need("%s replaced -- a job through the bus, as the panel replaces it: its old member removed, and back as a "
             "new one" % lost, job_ok(out, "nbs.host_replace") and js is not None and js.get("host") == lost
             and num(js.get("removed")) == old and num(js.get("member")) not in (None, old), out)
        new = num(js["member"])
        need("three voters again, %s's new member among them" % lost,
             ipct.wait_for(lambda: agreed(sh, 3) and (status(sh[fi]) or {}).get("member") == new, 60, 1))
        out = sh[li].run("nbs host add %s" % lost)
        check("%s added again: its new incarnation" % lost, ("%s is member %d" % (lost, new)) in out, out)
        check("%s's new member sent the state: the same volumes and chunk servers as the others'" % lost,
              ipct.wait_for(lambda: stored_alike(sh), 30, 1))
        check("as a snapshot: %s's new log has one" % lost, compacted(sh[fi]))

        # -- a fourth host, and one of four lost for good (N9f): the leader's
        # controller has the lost host's cs down, then out, and d joins
        # every set it was in, in its place --
        di = len(HOSTS)
        need("d boots", pt.wait_log(boot(di), "boot: complete", 300) and addressed(di))
        sh.append(ipct.Shell(hub.shell(di)))
        d = sh[di]
        out = a.run("cluster invite %s %s %s" % (LATE, ip(di), key_of(d)))
        token = token_of(out)
        need("a invites d", token is not None, out)
        out = d.run("cluster join %s" % token)
        need("d joins the registry", "joined as node" in out, out)
        need("every host up to d, and d to every host",
             ipct.wait_for(lambda: all(ipct.peer_up(x, LATE) for x in sh[:di])
                           and all(ipct.peer_up(d, h) for h in HOSTS), 60, 1))
        name = leader_of(a)
        need("a leader agreed on", name in HOSTS, name)
        li = ALL.index(name)
        out = sh[li].run("nbs host add %s" % LATE)
        need("d added", re.search(r"d is member \d+", out) is not None, out)
        need("four members, four voters, one leader, as every host says", ipct.wait_for(lambda: agreed(sh, 4), 60, 1))
        out = d.run("nbs devices add %s" % ids[LATE][0])
        need("d's device in the metadata", "in the metadata" in out, out)
        need("d's cs takes its device in and serves", ipct.wait_for(lambda: serving(di, 1), CS_S, 1), d.run("nbscs"))
        out = sh[li].run("nbs io write api1 0 65536 0x61")
        need("api1 written, on a, b and c -- made before d", "65536 bytes of 0x61 written" in out, out)
        out = sh[li].run("nbs io write api1 %d 65536 0x62" % (CHUNK_MIB << 20))
        need("and its second chunk", "65536 bytes of 0x62 written" in out, out)
        out = sh[li].run("nbs io close api1")
        need("and closed", "closed on its replicas" in out, out)
        out = sh[li].run("nbs io detach api1")
        need("and let go", "api1 detached" in out, out)
        check("every chunk at three replicas", ipct.wait_for(lambda: whole(sh[li]), 240, 3), sh[li].run("nbs status"))
        xi = next(i for i in range(n) if i != li)
        gone_for_good = HOSTS[xi]
        kill(xi)
        live = [i for i in range(len(ALL)) if i != xi]

        def at_three(x):
            h = health(x)
            return h is not None and h[0] > 0 and h[1:5] == (0, 0, 0, 0) and h[5] == 0

        check("%s lost for good: its cs out, %d s on" % (gone_for_good, OUT_S),
              ipct.wait_for(lambda: (health(sh[li]) or (0,) * 7)[6] == 1, 90, 2), sh[li].run("nbs status"))
        check("d joined every set %s was in, in its place, its copies done: every chunk at three replicas, none "
              "being copied" % gone_for_good, ipct.wait_for(lambda: at_three(sh[li]), 300, 3),
              [sh[i].run("nbs status") for i in live])
        out = d.run("nbs io read api1 0 65536")
        check("api1 read on d, from its own replica", "65536 bytes at 0 of api1, from d: 0x61x65536" in out, out)
        out = d.run("nbs io read api1 %d 65536" % (CHUNK_MIB << 20))
        check("and its second chunk", ("65536 bytes at %d of api1, from d: 0x62x65536" % (CHUNK_MIB << 20)) in out,
              out)
        js = json_of(sh[li].run('mgmt call nbs host_remove {"host":"%s"}' % gone_for_good))
        check("%s removed, for good -- through the bus" % gone_for_good,
              js is not None and js.get("host") == gone_for_good and num(js.get("member")) is not None, js)
        need("three members again, d among them, as every host alive says",
             ipct.wait_for(lambda: agreed([sh[i] for i in live], 3), 60, 1))

        # -- rot (N9e): a sector of a closed chunk spoiled under a running
        # host's cs, through QEMU's monitor -- spoiled while the host was off,
        # its member back's copy would mend it before the scrub looked; the
        # leader's scrub says it, and a person has the member copied again --
        name = leader_of(d)
        need("a leader agreed on", name in ALL, name)
        ld = sh[ALL.index(name)]
        rot = b"\x4e" * 65536
        out = ld.run("nbs io write more 0 65536 0x4e")
        need("more written, its chunk", "65536 bytes of 0x4e written" in out, out)
        out = ld.run("nbs io close more")
        need("and closed", "closed on its replicas" in out, out)
        out = ld.run("nbs io detach more")
        need("and let go", "more detached" in out, out)

        def found_at(i):
            """Where in host i's pool the chunk's bytes are, if once."""
            import mmap
            with open(pools[i], "rb") as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as data:
                at = data.find(rot)
                return at if at >= 0 and data.find(rot, at + 1) < 0 else None

        held = {i: found_at(i) for i in live}
        holders = [i for i in live if held[i] is not None]
        need("more's chunk on three hosts' pools, once on each", len(holders) == 3,
             {ALL[i]: held[i] for i in live})
        yi = next(i for i in holders if ALL[i] != name)
        spoiled = held[yi] + 8192
        ipct.hmp(qmp(yi), 'qemu-io more0 "write -P 0xb1 %d 4096"' % spoiled)
        with open(pools[yi], "rb") as f:
            f.seek(spoiled)
            need("a sector of it spoiled on %s, under its cs" % ALL[yi], f.read(4096) == b"\xb1" * 4096)
        finding = re.compile(r"nbs: scrub: chunk (\d+) of set (\d+) \(version (\d+)\): (\w+)'s copy is unlike the two "
                             r"others' -- `nbs replica bad (\d+) (\w+)` has it copied again")
        # The leader's scrub: whichever member leads by then -- a leader
        # may change under a loaded host, the finding then the new one's
        sld, out = said_by_one([sh[i] for i in live], "nbs status", lambda o: finding.search(o) is not None)
        m = finding.search(out)
        need("the leader's scrub says %s's copy unlike the two others', with the command" % ALL[yi],
             m is not None and m.group(4) == ALL[yi] and m.group(6) == ALL[yi], out)
        out = ld.run("nbs replica bad %s %s" % (m.group(5), ALL[yi]))
        check("%s's cs taken down in set %s, to join its place again" % (ALL[yi], m.group(5)),
              "taken down in set %s" % m.group(5) in out and "joins its own place again" in out, out)
        check("its copy done: every chunk at three replicas, none being copied",
              ipct.wait_for(lambda: at_three(ld), 240, 3), [sh[i].run("nbs status") for i in live])
        out = sh[yi].run("nbs io read more 0 65536")
        check("more read on %s, from its own replica, as written" % ALL[yi],
              ("65536 bytes at 0 of more, from %s: 0x4ex65536" % ALL[yi]) in out, out)
        with open(pools[yi], "rb") as f:
            f.seek(held[yi])
            check("and the sector spoiled on its pool as it was", f.read(65536) == rot)
        out = eventually(sld, "nbs status", lambda o: "copy was unlike the two others' -- the set is at version" in o)
        check("the finding shown as history: the set moved on", finding.search(out) is None
              and "copy was unlike the two others' -- the set is at version" in out, out)

        # -- a member removed, and refused when added again as it was --
        name = leader_of(d)
        gi = next(i for i in live if i < n and HOSTS[i] != name)
        gone = HOSTS[gi]
        out = sh[ALL.index(name)].run("nbs host remove %s" % gone)
        need("%s removed" % gone, "removed, for good" in out, out)
        others = [sh[i] for i in live if i != gi]
        need("two members, two voters, as the others say", ipct.wait_for(lambda: agreed(others, 2), 30, 1))
        out = sh[ALL.index(name)].run("nbs host add %s" % gone)
        check("%s, still its old member, refused: an incarnation removed is never taken again" % gone,
              "never taken again" in out, out)
        out = sh[ALL.index(name)].run("nbs cs")
        check("%s's chunk server kept, taking no new chunks" % gone,
              re.search(r"^\s+%s\s.*\(no member: takes no new chunks\)$" % gone, out, re.M) is not None, out)
        out = sh[ALL.index(name)].run("nbs volume create late 4")
        check("and so a volume refused: fewer than three hosts take new chunks",
              "fewer than three hosts take new chunks" in out, out)

        # -- the scrub (N9e): the leader has looked, and found nothing unlike --
        # the volumes left -- disk2, more, api1 -- were never written: more
        # written now, so that a chunk is held, on the two members of its
        # set left
        ld = sh[ALL.index(name)]
        out = ld.run("nbs io write more 0 65536 0x6b")
        need("more written, its chunk", "65536 bytes of 0x6b written" in out, out)
        out = ld.run("nbs io close more")
        need("and closed", "closed on its replicas" in out, out)
        out = ld.run("nbs io detach more")
        need("and let go", "more detached" in out, out)
        scrubbed = re.compile(r"the scrub, a chunk every \d+ s as this host's member leads: (\d+) alike, (\d+) held by "
                              r"none, \d+ let be, (\d+) unlike")
        out = eventually(ld, "nbs status",
                         lambda o: (lambda m: m is not None and int(m.group(1)) > 0 and int(m.group(2)) > 0)(
                             scrubbed.search(o)))
        m = scrubbed.search(out)
        check("the leader's scrub found the chunk written alike on its members, the others held by none, and no "
              "finding of now -- the rot's, shown as history, its one",
              m is not None and int(m.group(1)) > 0 and int(m.group(2)) > 0 and finding.search(out) is None, out)

        # -- recover (V1a): one of the two members left lost for good, and
        # the other made the NBS cluster's one voter --
        pair = [i for i in live if i != gi]
        si, xi = pair
        out = sh[si].run("nbs recover")
        check("recover refused while the majority answers", "recover is for an NBS cluster whose majority" in out
              or "answers" in out, out)
        kill(xi)
        s = sh[si]
        check("%s, its majority gone, follows no leader" % ALL[si], ipct.wait_for(lambda: leader_of(s) is None, 30, 1))
        out = s.run("nbs recover")
        check("recover says what it does first", "To go ahead: nbs recover store" in out
              and ("the members removed: %s" % ALL[xi]) in out, out)
        out = s.run("nbs recover erots")
        check("a name not the NBS cluster's refused", "not this cluster's name" in out, out)
        out = s.run("nbs recover store")
        need("recover: %s's member the one voter, %s's removed" % (ALL[si], ALL[xi]),
             ("one voter now; removed for good: %s" % ALL[xi]) in out, out)
        need("%s leads alone, one member and one voter" % ALL[si], ipct.wait_for(lambda: agreed([s], 1), 30, 1))
        check("and commits", commits(s))
    except PlainDone:
        pass
    except Stop as e:
        print("nbs-test: stopped at \"%s\": the rest stands on it" % e, flush=True)
    finally:
        for i in range(len(ALL)):
            kill(i)
        hub.close()
        text = "".join(open(l, errors="replace").read() for l in logs if os.path.exists(l))
        check("nothing panicked", "PANIC" not in text)
        if args.keep or FAILED:
            print("nbs-test: logs in %s" % tmp)
        else:
            shutil.rmtree(tmp, ignore_errors=True)
    print("nbs-test: %s" % ("FAILED: " + "; ".join(FAILED) if FAILED else "passed"))
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
