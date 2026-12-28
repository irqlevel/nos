#!/usr/bin/env python3
"""Two disposable nos guests, a dedicated ssh-agent, a separate private LAN.
Run after make nocheck. Needs QEMU and OpenSSH, no administrator keys.
"""
import contextlib
import os
from pathlib import Path
import shutil
import socket
import subprocess as sp
import tempfile
import time

import hub
import parttest

ROOT = Path(__file__).resolve().parents[1]


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def key(path):
    sp.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", path], check=True)
    return sp.check_output(["ssh-keygen", "-lf", str(path) + ".pub"], text=True).split()[1]


@contextlib.contextmanager
def process(cmd):
    p = sp.Popen(cmd, stdout=sp.DEVNULL)
    try:
        yield p
    finally:
        if p.poll() is None:
            p.terminate()
            p.wait(timeout=15)


def wait(test, seconds=100):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if test():
            return
        time.sleep(0.5)
    raise RuntimeError("timeout")


def main(tmp):
    ident = tmp / "key"
    key(ident)
    env = dict(os.environ, SSH_AUTH_SOCK=str(tmp / "agent"))
    guest = [port(), port()]
    pins = []
    for i in range(2):
        root = tmp / str(i)
        (root / "etc/ssh").mkdir(parents=True)
        (root / "lib/modules").mkdir(parents=True)
        pins.append(key(root / "etc/ssh/ssh_host_ed25519_key"))
        shutil.copy(str(ident) + ".pub", root / "etc/ssh/authorized_keys")
        (root / "etc/setup").mkdir()
        shutil.copytree(ROOT / "build/image/setup", root / "lib/setup")
        for m in ["sshd", "ipcnet", "cluster", "vnet", "hv", "nbs-mds", "nbs-cs"]:
            ko = m + ".ko"
            shutil.copy(ROOT / "out/x86_64/modules" / ko, root / "lib/modules" / ko)
        (root / "etc/rc").write_text("insmod /lib/modules/sshd.ko\nsshd start\n")
        public = 'dhcp_eth0 = true\n' if i else 'ip_eth0 = "10.0.2.15/24"\ngw_eth0 = "10.0.2.2"\n'
        # On b simulate a power loss between removing the old net.toml
        # and renaming its fully synced replacement.
        path = root / ("etc/net.toml.new" if i else "etc/net.toml")
        path.write_text(public + '# management\ndefault = "eth0"\ndhcp_eth1 = false\n')
    first = tmp / "0"
    (first / "etc/setup/cluster.toml").write_text('name = "lab"\ninterface = "eth1"\n')
    (first / "etc/setup/vnet.toml").write_text(
        'encryption = true\n[networks.lan]\nsubnet = "10.77.10.0/24"\n'
        '[networks.backend]\nsubnet = "10.77.20.0/24"\nmtu = 1350\nencryption = false\n')
    (first / "etc/setup/nbs.toml").write_text('name = "store"\nencryption = false\n')
    (first / "custom.nos").write_text(
        "args item:name\nexpect ${item} | version\nexpect missing | version\nrun net\n")
    (first / "lease.nos").write_text("config cluster.toml\non all\n    expect ${ip} | net\nend\n")
    (first / "invalid.nos").write_text("module cluster\ninvalid\n")
    (first / "fail.nos").write_text("run missingcommand\nrun touch /should-not-exist\n")
    (first / "peer.nos").write_text("hosts\non peers run missingcommand\nrun touch /should-not-exist\n")

    def ssh(i, cmd, expect="", status=0, forward=True, answers=None):
        result = sp.run(["ssh", "-F", "/dev/null", "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
                         "-o", "ConnectTimeout=10", "-o", "LogLevel=ERROR", "-o", "UserKnownHostsFile=/dev/null",
                         "-o", "StrictHostKeyChecking=no", "-A" if forward else "-a", "-i", ident,
                         "-tt" if answers else "-T", "-p", str(guest[i]), "root@127.0.0.1", cmd],
                        input=answers, env=env, text=True, capture_output=True, timeout=180)
        print("$", cmd, "\n", result.stdout[:1500], result.stderr, flush=True)
        diagnostic = status and cmd.split()[0] in ("ssh", "setup", "script")
        assert result.returncode == status, (cmd, result.returncode)
        assert expect in (result.stderr if diagnostic else result.stdout), (cmd, expect)
        return result.stdout

    with contextlib.ExitStack() as stack:
        stack.enter_context(process(["ssh-agent", "-D", "-a", env["SSH_AUTH_SOCK"]]))
        wait(lambda: Path(env["SSH_AUTH_SOCK"]).exists(), 5)
        sp.run(["ssh-add", ident], env=env, check=True)
        # A single switched LAN with a reserved DHCP lease for each MAC.
        # Both endpoints survive a guest restart and can boot in any order.
        lan = stack.enter_context(contextlib.closing(hub.Hub(2, 48640).start()))
        logs = []
        machines = []
        for i in range(2):
            img = tmp / ("%d.img" % i)
            log = tmp / ("%d.log" % i)
            logs.append(log)
            sp.run([ROOT / "scripts/mkrootfs.sh", img, "128", tmp / str(i)], check=True)
            storage = []
            if i == 0:
                pool = tmp / "pool.img"
                parttest.gpt_image(pool, size_mb=640, parts=[(2048, 301 * 2048 - 1), (301 * 2048, 601 * 2048 - 1)],
                                   marked=False)
                storage = ["-drive", "file=%s,format=raw,if=none,id=pool" % pool,
                           "-device", "virtio-blk-pci,drive=pool,disable-legacy=on"]
            machines.append([
                "qemu-system-x86_64", "-display", "none", "-m", "1024", "-smp", "4", "-no-reboot",
                "-cdrom", os.getenv("NOS_ISO", ROOT / "nos.iso"), "-serial", "file:" + str(log),
                "-drive", "file=%s,format=raw,if=none,id=d" % img, "-device", "virtio-blk-pci,drive=d,disable-legacy=on",
                *storage, "-device", "virtio-rng-pci",
                "-netdev", "user,id=mgmt,hostfwd=tcp:127.0.0.1:%s-:22" % guest[i],
                "-device", "virtio-net-pci,netdev=mgmt,disable-legacy=on",
                "-netdev", lan.netdev(i),
                "-device", "virtio-net-pci,netdev=lan,mac=%s,disable-legacy=on" % lan.mac(i),
                "-netdev", "user,id=lease,net=172.26.9.0/24,dhcpstart=172.26.9.%d" % (i + 15),
                "-device", "virtio-net-pci,netdev=lease,mac=52:54:00:12:22:0%d,disable-legacy=on" % i,
                "-netdev", "user,id=overlap",
                "-device", "virtio-net-pci,netdev=overlap,mac=52:54:00:13:22:0%d,disable-legacy=on" % i])

        def boot():
            for log in logs:
                log.write_text("")
            procs = [stack.enter_context(process(cmd)) for cmd in machines]
            for log in logs:
                wait(lambda: "sshd: listening on port 22" in log.read_text(errors="replace"), 300)
            return procs

        try:
            procs = boot()
            for i in range(2):
                ssh(i, "net", "10.0.2.15")
                ssh(i, "net private eth0 dhcp apply", "dedicated", 1)
                ssh(i, "net private eth1 10.0.2.7/24", "overlaps", 1)
                ssh(i, "net private eth2 dhcp", "pending")
            ssh(0, "net private eth3 dhcp apply", "DHCP timeout", 1)
            assert "eth3" not in ssh(0, "cat /etc/net.toml", "# management")
            ssh(0, "net private eth3 auto", "has no address", 1)
            ssh(0, "net private eth3 10.79.0.0/31", "pending")
            ssh(0, "setup init", "ready")
            ssh(0, "setup", "a added to hosts.toml", answers="1\ra\rlocal\r")
            peer = "setup host add b 10.0.2.2:%s" % guest[1]
            ssh(0, peer, pins[1], 1)
            ssh(0, peer + " " + pins[0], "host key verification failed", 1)
            assert "[b]" not in ssh(0, "cat /etc/setup/hosts.toml", "[a]")
            ssh(0, peer + " " + pins[1], "added")
            ssh(0, "setup hosts", "[b]")
            ssh(0, "setup", "saved", answers="2\ra\rdhcp\reth2\r")
            ssh(0, "setup ip b dhcp eth2", "saved")
            ssh(0, "setup plan", "dhcp pending")
            ssh(0, "script /lease.nos", "172.26.9.16")
            ssh(0, "setup plan", "172.26.9.")
            for i in range(2):
                ssh(i, "net private eth2 auto", "172.26.9.")
                ssh(i, "net private eth2 10.9.0.1/24 apply", "different", 1)
                assert "dhcp_eth2 = true" in ssh(i, "cat /etc/net.toml", "# management")
            ssh(0, "setup ip a 10.9.0.1/24 eth1", "saved")
            ssh(0, "setup ip b 10.9.0.1/24 eth1", "duplicate private IP", 1)
            ssh(0, "setup ip b 10.77.0.3/30 eth1", "private IPv4", 1)
            ssh(0, "setup ip b dhcp eth9", "saved")
            ssh(0, "setup apply", "unknown network interface", 1)
            assert "10.9.0.1" not in ssh(0, "net")
            ssh(0, "setup ip b dhcp eth1", "saved")
            ssh(0, "setup check", "configuration checked")
            ssh(0, "setup plan", "network backend 10.77.20.0/24 1350 no")
            assert "10.9.0.1" not in ssh(0, "net")
            ssh(0, "setup apply", "done")
            for i in range(2):
                ip = "10.9.0.%d/24" % (i + 1)
                ssh(i, "net", ip)
                saved = ssh(i, "cat /etc/net.toml", "dhcp_eth1 = true" if i else ip)
                assert "# management" in saved and saved.count("ip_eth1") == (0 if i else 1)
                assert ("dhcp_eth0 = true" if i else 'gw_eth0 = "10.0.2.2"') in saved
            assert lan.acked == {1}
            ssh(0, "setup apply", "done")
            ssh(0, "setup ip b dhcp eth2", "saved")
            ssh(0, "setup apply", "cluster hosts has 10.9.0.2", 1)
            ssh(0, "setup ip b auto eth1", "saved")
            ssh(0, "setup status", "traffic encryption off")
            ssh(0, "vnet list", "plain")
            ssh(0, "setup nbs devices", "[b]")
            ssh(0, "ssh b version", "ssh -A", 1, False)
            ssh(0, "ssh root@10.0.2.2:%s %s version" % (guest[1], pins[0]), "host key verification failed", 1)
            ssh(0, "ssh b version", "nos ")
            ssh(0, "cat", "usage:", 2)
            for cmd in ("lsblk bad", "random 0", "entropy bad", "mount ramfs", "format", "ipc ping",
                        "net gro missing", "net tcp missing", "tcpstat bad", "udpsend", "trace invalid",
                        "profile bogus", "lscpu bad", "rc bad", "lsmod unexpected", "mgmt bad", "nslookup"):
                ssh(0, cmd, status=2)
            for cmd in ("image ls /absent", "partitions missing", "raid status md77", "ls /absent",
                        "find /absent", "cat /absent", "insmod missing", "mgmt describe missing"):
                ssh(0, cmd, status=1)
            ssh(0, "stat /absent", "not found", 1)
            ssh(0, "ssh b missingcommand", "exit 127", 127)
            ssh(0, "script /fail.nos", "/fail.nos:1", 127)
            ssh(0, "script /peer.nos", "/peer.nos:2", 127)
            ssh(0, "stat /should-not-exist", "not found", 1)
            ssh(0, "script /invalid.nos", "line 2", 1)
            assert "eth0" not in ssh(0, "script /custom.nos nos", "/custom.nos:3", 1)
            ssh(0, "setup --dry-run cluster lab", "preview only", forward=False)
            ssh(0, "setup disks confirm", "missing disk ID", 1)
            ssh(0, "setup panel", "panel.pass", 1)
            assert "cluster" in ssh(0, "lsmod")
            for cmd in ["cluster lab", "vnet lan 10.77.10.0/24", "nbs store"]:
                ssh(0, "setup " + cmd, "done")
                time.sleep(2)
                ssh(0, "setup " + cmd, "done")
            for cmd in ("hv nonsense", "hv forward add", "hv disk", "hv fw bad extra", "hv probe nonsense",
                        "hv save", "hv restore", "hv convert", "hv clone", "hv delete"):
                ssh(0, cmd, status=2)
            for cmd in ("hv stop missing", "hv console missing", "hv wait missing ready", "hv send missing x",
                        "hv probe del missing", "vnet host add missing", "nbs host add missing", "cluster init lab"):
                ssh(0, cmd, status=1)
            ssh(0, "vnet fw default add allow in from net", "allow in from net")
            for i in range(2):
                ssh(i, "hv probe add p%d network=vnet:lan address=10.77.10.%d" % (i, i+10), "(vnet:lan)")
            for i in range(2):
                assert ssh(i, "cluster hosts").count("voter") == 2
                ssh(i, "vnet list", "10.77.10.0/24")
                wait(lambda: "hop known key to it had" in " ".join(ssh(i, "hv tunnel").split()), 30)
                assert ssh(i, "nbs hosts").count("voter") == 2
                assert ssh(i, "cat /etc/rc").count("ipcnet start") == 1
            for i in range(2):
                ssh(i, "hv probe ping p%d 10.77.10.%d count=3 secs=5" % (i, 11-i), "3 answered")
            ssh(0, "setup nbs add a vdb", "no device with a stable ID", 1)
            for device in ["vdb1", "vdb2", "vdb1"]:
                ssh(0, "setup nbs add a " + device, "selected")
            selection = ssh(0, "cat /etc/setup/nbs.toml", "[devices]")
            assert selection.count("part:") == 2 and "vdb" not in selection
            preview = ssh(0, "setup --dry-run disks confirm", "preview only")
            assert preview.count("disk part:") == 2
            ssh(0, "setup apply", "initialization is separate")
            assert "part:" not in ssh(0, "nbs devices")
            ssh(0, "setup disks confirm", "in the metadata")
            for i in range(2):
                ssh(i, "poweroff")
                procs[i].wait(timeout=45)
            boot()
            for i in range(2):
                ssh(i, "net private eth1 auto", "10.9.0.%d/24" % (i + 1))
                ssh(i, "net private eth2 dhcp", "172.26.9.%d" % (i + 15))
            ssh(0, "setup hosts", "[b]")
            ssh(0, "setup check", "configuration checked")
            print("deploy-test: all passed")
        except Exception:
            for log in logs:
                if log.exists():
                    print(log.read_text(errors="replace")[-1400:])
            raise


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="nos-deploy-") as work:
        main(Path(work))
