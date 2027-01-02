#!/usr/bin/env python3
"""Run disposable Ubuntu guests on a real NOS lab. Use an empty, isolated cluster.
The local directory pins the original cluster, guest UUIDs and the test network.
No physical node is rebooted or removed. See docs/testing.md for the procedure.
"""
import argparse
import concurrent.futures as cf
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import statistics
import subprocess
import textwrap
import time

SUBNET = "10.232.47.0/24"
RULE = "allow in tcp 29831 from " + SUBNET
CPU = 2
TESTS = ("net", "read", "write", "read4", "sync4", "mixed")


def check(ok, *message):
    if not ok:
        raise RuntimeError(*message)


def cli(*args, timeout=120):
    cmd = [args0.bin, "--context", args0.context, "--timeout", str(timeout), "-o", "json", *args]
    p = subprocess.run(cmd, text=True, capture_output=True, timeout=timeout+20)
    if p.returncode:
        raise RuntimeError(args[:4], p.returncode, p.stderr[-500:])
    return json.loads(p.stdout)


def parallel(rows, fn):
    # Each invocation also contacts the seed, which admits two concurrent handshakes.
    with cf.ThreadPoolExecutor(max_workers=2) as pool:
        return list(pool.map(fn, rows))


def save(file, data):
    tmp = file.with_suffix(".writing")
    tmp.write_text(json.dumps(data, indent=2)+"\n")
    tmp.replace(file)


def inventory():
    scan = cli("vm", "list")
    check(scan["complete"] and scan["clusterId"] == cfg["cluster"], "incomplete or different inventory")
    guests = {v["name"]: v for v in scan["items"]}
    check(len(guests) == len(scan["items"]), "ambiguous names")
    for v in guests.values():
        pin = root / (v["name"]+".guest")
        check(v["name"].startswith(cfg["prefix"]+"-") and pin.exists()
              and v["uuid"] == json.loads(pin.read_text())["uuid"], "unrelated VM", v["name"])
    return guests


def health():
    nodes = cli("nodes")["items"]
    check(set(n["name"] for n in nodes) == set(cfg["nodes"]), "membership changed")
    check(all(n["status"] == "ready" and not n["maintenance"] for n in nodes), "host not ready")
    status = cli("db", "status", "control")
    check(status["stable"] and status["confirmed"] and status["group_id"] == cfg["control"], "control not ready")
    alerts = cli("nbs", "alerts")["alerts"]
    check(all(r["kind"] == "ok" for r in alerts), "NBS not healthy", alerts[:2])
    net = cli("vnet", "alerts")["alerts"]
    check(all(r["kind"] == "ok" for r in net), "VNet not healthy", net[:2])
    return cli("node", "capacity")["items"]


def clone_id(name):
    row = cli("nbs", "volume", "get", name)
    check(row["kind"] == "volume" and row["name"] == name and row["origin"] == cfg["image"]
          and row["size"] == 8 << 30 and row["health"] == "ok", "unexpected clone", name)
    return row["volume"]


def init():
    check(not config.exists(), "choose a new run directory")
    name = args0.prefix
    check(re.fullmatch(r"[a-z][a-z0-9]{3,15}", name), "use a dedicated short test prefix")
    nodes = args0.nodes.split(",")
    check(2 <= len(nodes) == len(set(nodes)) <= 8, "expected 2..8 different nodes")
    scan = cli("vm", "list")
    check(scan["complete"] and not scan["items"], "use an empty lab")
    check(not cli("vm", "managed")["items"], "no existing placements allowed")
    control = cli("db", "status", "control")
    cfg.update(nodes=nodes, cluster=scan["clusterId"], control=control["group_id"],
               prefix=name, image=args0.image, model=args0.model, context=args0.context)
    health()
    check(all(n["name"] != name and not ipaddress.ip_network(n["subnet"]).overlaps(ipaddress.ip_network(SUBNET))
              for n in cli("vnet", "list")["networks"]), "network already used")
    check(all(f["name"] != name for f in cli("vnet", "firewall", "list")["firewalls"]), "policy already used")
    check(any(i["name"] == cfg["image"] and i["health"] == "ok" for i in cli("image", "list")["images"]),
          "missing healthy image")
    guest = Path(__file__).with_name("cluster-load-guest.py").read_text()
    user = """#cloud-config
write_files:
  - path: /usr/local/bin/nos-load
    permissions: '0700'
    content: |
""" + textwrap.indent(guest, "      ") + """
  - path: /etc/systemd/system/nos-load.service
    content: |
      [Unit]
      After=network-online.target
      Wants=network-online.target
      Conflicts=serial-getty@ttyS0.service
      [Service]
      ExecStart=/usr/bin/python3 /usr/local/bin/nos-load
      [Install]
      WantedBy=multi-user.target
runcmd:
  - [systemctl, mask, --now, serial-getty@ttyS0.service]
  - [systemctl, daemon-reload]
  - [systemctl, enable, --now, nos-load.service]
"""
    (root/"seed.yaml").write_text(user)
    save(config, cfg)
    # Disposable resources have no durable desired-state registration.
    cli("vnet", "create", name, "--subnet", SUBNET, "--mtu", "1400", "--no-out", "--encrypt")
    row, = [v for v in cli("vnet", "list")["networks"] if v["name"] == name]
    check(row["encrypt"] and not row["out"], "test network should be isolated")
    cfg["vni"] = row["vni"]
    save(config, cfg)
    cli("vnet", "firewall", "create", name)
    cli("vnet", "firewall", "rule", "add", name, RULE)
    policy = cli("vnet", "firewall", "get", name)
    cfg.update(firewall=policy["id"], fabric=policy["group_id"])
    cfg["ready"] = True
    save(config, cfg)
    print("ready", name, nodes)


def read(vm, tag):
    position = max(0, vm.get("console_bytes", 0)-8192)
    for _ in range(4):
        result = cli("call", "vm", "console_read", json.dumps(dict(name=vm["name"],
                     max_bytes=65536, **{"from": position})), "--node", vm["owner"])
        for line in reversed(result["text"].splitlines()):
            if "NOSLOAD " in line:
                try:
                    event = json.loads(line.split("NOSLOAD ", 1)[1])
                except ValueError:
                    continue
                if event["tag"] == tag or event["tag"] == "startup":
                    check("error" not in event, vm["name"], event)
                    return event
        if result["next"] >= result["total"] or result["next"] <= position:
            break
        position = result["next"]
    return None


def collect(guests, tag, timeout):
    deadline = time.monotonic()+timeout
    seen = {}
    while True:
        todo = [v for v in guests.values() if v["name"] not in seen]
        for v, result in zip(todo, parallel(todo, lambda vm: read(vm, tag))):
            if result is not None:
                seen[v["name"]] = dict(result, owner=v["owner"], uuid=v["uuid"])
        if len(seen) == len(guests):
            return seen
        check(time.monotonic() < deadline, "guest response timeout", sorted(set(guests)-set(seen)))
        time.sleep(3)


def grow():
    check(1 <= args0.per_host <= 12 and cfg.get("ready"), "expected 1..12 VMs per node and a ready network")
    ram = args0.memory_mib
    check(2048 <= ram <= 16384, "invalid guest memory")
    net = cfg["prefix"]
    current = inventory()
    waiting = []
    for i in range(args0.per_host):
        names = ["%s-%d-%02d" % (net, j, i) for j in range(len(cfg["nodes"]))]
        marker = root/("ready-%d.json" % i)
        if marker.exists():
            check(all(n in current and current[n]["state"] == "running" for n in names),
                  "previous batch missing or stopped")
            continue
        room = {h["node"]: h for h in health()}
        batch, pending = [], []
        for name, node in zip(names, cfg["nodes"]):
            if name in current:
                vm = current[name]
                check(vm["owner"] == node and vm["network"] == "vnet:" + net and not vm["protected"],
                      "previous guest changed", name)
                if vm["state"] == "running":
                    continue
                check(vm["state"] == "off" and vm["memory_mib"] == ram and vm["cpus"] == CPU,
                      "unexpected stopped guest", name)
            else:
                check(not (root/(name+".guest")).exists(), "do not replace missing VM", name)
                batch.append((name, node))
            h = room[node]
            check(not h["held"] and h["memory_mib"] - h["used_mib"] >= ram+8192
                  and h["cpus"] - h["used_cpus"] >= CPU+2, "insufficient headroom", node)
            pending.append((name, node))

        def create(item):
            name, node = item
            job = cli("vm", "create", name, "--node", node, "--cpus", str(CPU), "--memory", str(ram)+"MiB",
                      "--image", "nbs:"+cfg["image"], "--size", "8GiB", "--network", "vnet:"+net, "--firewall", net,
                      "--cpu-model", cfg["model"], "--user-data-file", str(root/"seed.yaml"),
                      "--wait", timeout=600)
            pin = root/(name+".guest")
            receipt = dict(uuid=job["result"]["uuid"], node=node, memory_mib=ram, operation=job["operation"])
            save(pin, receipt)
            receipt["volume"] = clone_id(name)
            save(pin, receipt)
            print("created", name, node, flush=True)

        # Pin the clone before trying to start it. A failed boot leaves a
        # complete, identifiable disk for retry or guarded cleanup.
        for item in batch:
            create(item)
        current = inventory()

        def start(item):
            name, node = item
            vm = current[name]
            check(vm["owner"] == node and vm["state"] in ("off", "running"), "unexpected VM", name)
            check(json.loads((root/(name+".guest")).read_text()).get("volume") is not None, "missing clone ID", name)
            if vm["state"] == "off":
                cli("vm", "start", name, "--node", node, "--via", node, "--wait", timeout=300)

        parallel(pending, start)
        current = inventory()
        check(all(current[n]["state"] == "running" for n in names), "incomplete batch")
        waiting.append((marker, names))
        # Bound concurrent cloud-init, prefill and NBS flush activity.
        if len(waiting) == 2 or i == args0.per_host-1:
            guests = {n: current[n] for _, group in waiting for n in group}
            ready = collect(guests, "ready", 300)
            for path, group in waiting:
                save(path, {n: ready[n] for n in group})
            waiting.clear()
            print("prefilled and ready", len(ready), flush=True)
    check(not waiting, "unexpected non-contiguous batch markers")
    print("capacity", health(), flush=True)


def snapshot():
    counters = ("name", "tx_bytes", "rx_bytes", "tx_frames", "rx_frames", "rx_dropped", "tx_refused")

    def network(node):
        rows = cli("node", "net", "interfaces", "--node", node)["interfaces"]
        return [{k: v for k, v in row.items() if k in counters} for row in rows]

    return dict(at=time.time(), capacity=health(), network=dict(zip(cfg["nodes"], parallel(cfg["nodes"], network))))


def cpu_sample():
    def read_cpu(node):
        return cli("call", "system", "cpus", "{}", "--node", node, timeout=15)
    return dict(zip(cfg["nodes"], parallel(cfg["nodes"], read_cpu)))


def cpu_usage(first, last):
    results = {}
    for node, a in first.items():
        b = last[node]
        ns = b["uptime_ns"] - a["uptime_ns"]
        idle = {r["cpu"]: r["idle_ns"] for r in a["cpus"]}
        check(ns > 0 and set(idle) == {r["cpu"] for r in b["cpus"]}, "CPU set changed", node)
        busy = [100 * (1 - (r["idle_ns"] - idle[r["cpu"]]) / ns) for r in b["cpus"]]
        results[node] = dict(seconds=ns / 1e9, average=statistics.mean(busy), maximum=max(busy))
    return results


def schedule(rows, targets, tag, op, seconds, start):
    def send(pair):
        vm, other = pair
        ms = round(1000 * (start - time.monotonic()))
        check(ms > 0, "could not schedule all guests together")
        msg = "\nNOSGO %s %s %d %d %s\n" % (tag, op, seconds, ms, other["ip"])
        ack = cli("call", "vm", "console_write", json.dumps(dict(name=vm["name"], text=msg)), "--node", vm["owner"])
        check(ack.get("queued") == len(msg), "partial command", vm["name"])
    parallel(list(zip(rows, targets)), send)


def probe():
    tag = secrets.token_hex(5)
    guests = inventory()
    rows = list(guests.values())
    check(rows and all(vm["state"] == "running" for vm in rows), "expected running guests")
    schedule(rows, rows, tag, "status", 1, time.monotonic()+max(5, len(rows)*.65))
    result = collect(guests, tag, 30)
    check(all(v.get("status") == "ready" for v in result.values()), "unready guests")
    save(root/("probe-"+tag+".json"), result)
    print("ready", tag, len(rows))


def streams(guests):
    # Interleave the current owners, including after a migration or a
    # balance move that returned a different VM to the original host.
    by_host = {h: [] for h in cfg["nodes"]}
    for name in sorted(guests):
        vm = guests[name]
        by_host[vm["owner"]].append(vm)
    check(len({len(group) for group in by_host.values()}) == 1, "restore even placement first")
    return [vm for group in zip(*by_host.values()) for vm in group]


def measure(op):
    tag = secrets.token_hex(5)
    guests = inventory()
    check(guests and all(vm["state"] == "running" and vm["network"] == "vnet:"+cfg["prefix"] and
          ipaddress.ip_address(vm["ip"]) in ipaddress.ip_network(SUBNET) for vm in guests.values()), "unready VM")
    rows = streams(guests) if op in ("net", "mixed") else list(guests.values())
    # Each complete round ends at the first VM of the next round.
    targets = rows[1:] + rows[:1]
    before = snapshot()
    start = time.monotonic()+max(5, len(rows)*.65)
    schedule(rows, targets, tag, op, args0.seconds, start)
    print("start", tag, len(rows), op, args0.seconds, "in", round(start-time.monotonic(),1), flush=True)
    end = start + args0.seconds
    usage = {}
    if args0.seconds >= 10:
        time.sleep(max(0, start+1-time.monotonic()))
        first = cpu_sample()
        time.sleep(max(0, end-2-time.monotonic()))
        usage = cpu_usage(first, cpu_sample())
    time.sleep(max(0,end+1-time.monotonic()))
    current = inventory()
    check(current.keys() == guests.keys(), "guest set changed during measurement")
    results = collect(current, tag, 100)
    check(all(v["op"] == op for v in results.values()), "unexpected result")
    after = snapshot()
    record = dict(tag=tag, operation=op, seconds=args0.seconds, before=before, after=after,
                  cpu=usage, results=results)
    save(root/("%02d-%s-%s.json" % (len(rows),op,tag)),record)
    print("result", tag, len(rows), op, "mbps",round(sum(v.get("mbps",0) for v in results.values())),
          "MiB/s",round(sum(v.get("mib_s",0) for v in results.values()),2),
          "IOPS",round(sum(v.get("iops",0) for v in results.values())),
          "median p99 ms",round(statistics.median(v.get("p99",0) for v in results.values()),2),flush=True)


def cleanup():
    name = cfg["prefix"]
    check(args0.confirm == name, "confirm this run's exact prefix")
    guests = inventory()
    check(not cli("vm", "managed")["items"], "managed VM present")

    def network():
        net, = [v for v in cli("vnet", "list")["networks"] if v["name"] == name]
        check(net["vni"] == cfg["vni"] and net["subnet"] == SUBNET and not net["out"] and net["encrypt"],
              "network changed")
        return net

    def firewall():
        f = cli("vnet", "firewall", "get", name)
        check((f["group_id"], f["id"]) == (cfg["fabric"], cfg["firewall"])
              and f["in"] == "deny" and f["out"] == "allow"
              and [r["rule"] for r in f["rules"]] == [RULE], "firewall changed")

    network()
    if not cfg.get("policy_deleted"):
        firewall()

    def destroy(vm):
        guest, owner = vm["name"], vm["owner"]
        check(vm["network"] == "vnet:" + name and not vm["protected"], "unexpected guest", guest)
        if vm["state"] == "running":
            cli("vm", "stop", guest, "--node", owner, "--wait", timeout=200)
        row = cli("vm", "describe", guest, "--node", owner)
        check(row["vm"]["state"] == "off" and row["vm"]["uuid"] == vm["uuid"] and not row.get("control_group")
              and [d["path"] for d in row["disks"] if not d["read_only"]] == ["nbs:" + guest], "changed VM")
        pin = json.loads((root/(guest+".guest")).read_text())
        check(pin.get("volume") == clone_id(guest), "NBS volume identity changed", guest)
        cli("vm", "delete", guest, "--node", owner, "--confirm", guest, "--wait", timeout=240)
        print("deleted", guest, flush=True)

    def clean_host(node):
        for vm in guests.values():
            if vm["owner"] == node:
                destroy(vm)

    parallel(cfg["nodes"], clean_host)
    check(not inventory(), "VM cleanup incomplete")
    check(network()["ports"] == 0, "test network still active")
    if not cfg.get("policy_deleted"):
        firewall()
        cli("vnet", "firewall", "delete", name, "--confirm", name)
        cfg["policy_deleted"] = True
        save(config, cfg)
    cli("vnet", "delete", name, "--confirm", name)
    check(not any(v["name"] == name for v in cli("vnet", "list")["networks"]), "network still present")
    health()


def main():
    if args0.command == "init":
        init()
        return
    cfg.update(json.loads(config.read_text()))
    check(args0.context == cfg["context"], "context changed")
    if args0.command == "grow":
        grow()
    elif args0.command == "status":
        print(len(inventory()), "guests", health())
    elif args0.command == "probe":
        probe()
    elif args0.command == "measure":
        check(1 <= args0.seconds <= 180 and args0.repeat in range(1, 11), "invalid duration or repetitions")
        for _ in range(args0.repeat):
            for op in args0.tests:
                measure(op)
    elif args0.command == "cleanup":
        cleanup()


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--context", required=True)
    parser.add_argument("--directory", type=Path, required=True)
    parser.add_argument("--bin", default="nosctl")
    subs = parser.add_subparsers(dest="command", required=True)
    setup = subs.add_parser("init")
    for field in ("prefix", "nodes", "image", "model"):
        setup.add_argument("--" + field, required=True)
    growth = subs.add_parser("grow")
    growth.add_argument("--per-host", type=int, required=True)
    growth.add_argument("--memory-mib", type=int, default=8192)
    subs.add_parser("status")
    subs.add_parser("probe")
    test = subs.add_parser("measure")
    test.add_argument("--seconds", type=int, default=20)
    test.add_argument("--repeat", type=int, default=1)
    test.add_argument("tests", nargs="+", choices=TESTS)
    subs.add_parser("cleanup").add_argument("--confirm", required=True)
    args0 = parser.parse_args()
    root = args0.directory
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    config = root/"run.json"
    cfg = {}
    main()
