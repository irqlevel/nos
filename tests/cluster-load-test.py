#!/usr/bin/env python3
"""Offline safety checks for cluster-load.py. Does not connect to a host."""
import importlib.util
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("bench", Path(__file__).with_name("cluster-load.py"))
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


class Lab(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        bench.root = Path(tmp.name)
        bench.config = bench.root/"run.json"
        bench.cfg = dict(cluster="one", nodes=["a", "b"], prefix="lab1", control="primary", image="base",
                         vni=4, fabric="fabric", firewall=12)
        bench.args0 = SimpleNamespace(confirm="lab1")
        self.name = "lab1-0-00"
        self.vm = dict(name=self.name, uuid="original", state="off", owner="a",
                       protected=False, network="vnet:lab1")
        self.inventory = dict(complete=True, clusterId="one", items=[self.vm])
        self.network = dict(name="lab1", subnet=bench.SUBNET, vni=4, out=False, encrypt=True, ports=0)
        self.policy = {"group_id": "fabric", "id": 12, "rules": [dict(rule=bench.RULE)],
                       "in": "deny", "out": "allow"}
        self.disk = dict(path="nbs:"+self.name, read_only=False)
        self.writes = []
        bench.save(bench.root/(self.name+".guest"), dict(uuid="original", node="a", volume=10))
        mock = patch.object(bench, "cli", side_effect=self.cli)
        mock.start()
        self.addCleanup(mock.stop)

    def cli(self, *args, **kwargs):
        if args == ("vm", "list"):
            return self.inventory
        if args == ("vm", "managed"):
            return {"items": []}
        if args == ("vnet", "list"):
            return {"networks": [self.network]}
        if args[:3] == ("vnet", "firewall", "get"):
            return self.policy
        if args[:2] == ("vm", "describe"):
            return dict(vm=self.vm, disks=[self.disk])
        if args[:3] == ("nbs", "volume", "get"):
            return dict(name=args[3], origin="base", size=8 << 30, kind="volume", health="ok", volume=11)
        self.writes.append(args)
        raise AssertionError(args)

    def refuses(self):
        with self.assertRaises(RuntimeError):
            bench.cleanup()
        self.assertEqual(self.writes, [])

    def test_refuse_partial_and_foreign_inventory(self):
        self.inventory["complete"] = False
        self.refuses()
        self.inventory.update(complete=True, clusterId="two")
        self.refuses()

    def test_refuse_replacement_and_protected_guests(self):
        self.vm["uuid"] = "replacement"
        self.refuses()
        self.vm.update(uuid="original", protected=True)
        self.refuses()

    def test_refuse_unrelated_disk(self):
        self.disk["path"] = "nbs:existing"
        self.refuses()

    def test_refuse_recreated_volume_with_same_name(self):
        self.refuses()

    def test_refuse_replaced_network_or_policy(self):
        self.network["vni"] = 5
        self.refuses()
        self.network["vni"] = 4
        self.policy["id"] = 13
        self.refuses()

    def test_matching_response_only(self):
        text = "NOSLOAD " + json.dumps(dict(tag="old")) + "\nNOSLOAD {broken"
        with patch.object(bench, "cli", return_value=dict(text=text, next=9, total=9)):
            self.assertIsNone(bench.read(self.vm, "new"))
            self.assertEqual(bench.read(self.vm, "old"), dict(tag="old"))

    def test_ring_after_exchanging_guests(self):
        guests = {name: dict(owner=host) for name, host in zip(("a0", "b0", "a1", "b1"), "aabb")}
        rows = bench.streams(guests)
        self.assertEqual([r["owner"] for r in rows], ["a", "b", "a", "b"])
        guests["b1"]["owner"] = "a"
        with self.assertRaises(RuntimeError):
            bench.streams(guests)

    def test_retry_after_start_failed_keeps_the_existing_clone(self):
        bench.cfg.update(ready=True, image="base", model="IvyBridge")
        bench.args0 = SimpleNamespace(per_host=1, memory_mib=8192)
        self.vm.update(cpus=2, memory_mib=8192)
        other = "lab1-1-00"
        capacity = [dict(node=n, held=False, memory_mib=32768, used_mib=0, cpus=8, used_cpus=0)
                    for n in bench.cfg["nodes"]]
        created = []

        def fake(*args, **kwargs):
            if args[:2] == ("vm", "create"):
                self.assertNotIn("--start", args)
                self.assertEqual(args[2], other)
                created.append(other)
                self.inventory["items"].append(dict(self.vm, name=other, owner="b", uuid="clone"))
                return dict(result=dict(uuid="clone"), operation=20)
            if args[:2] == ("vm", "start"):
                name = args[2]
                pin = json.loads((bench.root/(name+".guest")).read_text())
                vm = next(v for v in self.inventory["items"] if v["name"] == name)
                self.assertEqual(vm["uuid"], pin["uuid"])
                if name == other and not retry:
                    raise RuntimeError("no mailbox")
                vm["state"] = "running"
                return {}
            return self.cli(*args, **kwargs)

        with patch.object(bench, "cli", side_effect=fake), patch.object(bench, "health", return_value=capacity), \
                patch.object(bench, "collect", return_value={self.name: {}, other: {}}), patch("builtins.print"):
            retry = False
            with self.assertRaisesRegex(RuntimeError, "no mailbox"):
                bench.grow()
            retry = True
            bench.grow()
        self.assertEqual(created, [other])

    def test_cpu_occupancy_uses_actual_sample_interval(self):
        def sample(t, a, b):
            return {"a": dict(uptime_ns=t, cpus=[dict(cpu=0, idle_ns=a), dict(cpu=1, idle_ns=b)])}
        first, last = sample(10, 4, 8), sample(110, 4, 58)
        usage = bench.cpu_usage(first, last)["a"]
        self.assertEqual((usage["maximum"], usage["average"]), (100, 75))
        with self.assertRaises(RuntimeError):
            bench.cpu_usage(last, first)


if __name__ == "__main__":
    unittest.main()
