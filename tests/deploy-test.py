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
    lan = port()
    pins = []
    for i in range(2):
        root = tmp / str(i)
        (root / "etc/ssh").mkdir(parents=True)
        (root / "lib/modules").mkdir(parents=True)
        pins.append(key(root / "etc/ssh/ssh_host_ed25519_key"))
        shutil.copy(str(ident) + ".pub", root / "etc/ssh/authorized_keys")
        shutil.copytree(ROOT / "build/image/setup", root / "etc/setup")
        for m in ["sshd", "ipcnet", "cluster", "vnet", "hv", "nbs-mds", "nbs-cs"]:
            ko = m + ".ko"
            shutil.copy(ROOT / "out/x86_64/modules" / ko, root / "lib/modules" / ko)
        (root / "etc/rc").write_text("insmod /lib/modules/sshd.ko\nsshd start\n")
        (root / "etc/net.toml").write_text('dhcp_eth0 = true\nip_eth1 = "10.77.0.%d/30"\n' % (i + 1))
    first = tmp / "0"
    (first / "etc/setup/hosts").write_text(
        "a eth1 10.77.0.1 local\nb eth1 10.77.0.2 10.0.2.2:%s %s\n" % (guest[1], pins[1]))
    (first / "custom.nos").write_text(
        "args item:name\nexpect ${item} | version\nexpect missing | version\nrun net\n")
    (first / "invalid.nos").write_text("module cluster\ninvalid\n")
    (first / "fail.nos").write_text("run missingcommand\nrun touch /should-not-exist\n")
    (first / "peer.nos").write_text("hosts\non peers run missingcommand\nrun touch /should-not-exist\n")

    def ssh(i, cmd, expect="", status=0, forward=True):
        result = sp.run(["ssh", "-F", "/dev/null", "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
                         "-o", "ConnectTimeout=10", "-o", "LogLevel=ERROR", "-o", "UserKnownHostsFile=/dev/null",
                         "-o", "StrictHostKeyChecking=no", "-A" if forward else "-a", "-i", ident,
                         "-p", str(guest[i]), "root@127.0.0.1", cmd],
                        env=env, text=True, capture_output=True, timeout=180)
        print("$", cmd, "\n", result.stdout[:1500], result.stderr, flush=True)
        diagnostic = status and cmd.split()[0] in ("ssh", "setup", "script")
        assert result.returncode == status, (cmd, result.returncode)
        assert expect in (result.stderr if diagnostic else result.stdout), (cmd, expect)
        return result.stdout

    with contextlib.ExitStack() as stack:
        stack.enter_context(process(["ssh-agent", "-D", "-a", env["SSH_AUTH_SOCK"]]))
        wait(lambda: Path(env["SSH_AUTH_SOCK"]).exists(), 5)
        sp.run(["ssh-add", ident], env=env, check=True)
        logs = []
        for i in range(2):
            img = tmp / ("%d.img" % i)
            log = tmp / ("%d.log" % i)
            logs.append(log)
            sp.run([ROOT / "scripts/mkrootfs.sh", img, "128", tmp / str(i)], check=True)
            stack.enter_context(process([
                "qemu-system-x86_64", "-display", "none", "-m", "1024", "-smp", "4", "-no-reboot",
                "-cdrom", os.getenv("NOS_ISO", ROOT / "nos.iso"), "-serial", "file:" + str(log),
                "-drive", "file=%s,format=raw,if=none,id=d" % img, "-device", "virtio-blk-pci,drive=d,disable-legacy=on",
                "-device", "virtio-rng-pci",
                "-netdev", "user,id=mgmt,hostfwd=tcp:127.0.0.1:%s-:22" % guest[i],
                "-device", "virtio-net-pci,netdev=mgmt,disable-legacy=on",
                "-netdev", "socket,id=lan,%s=127.0.0.1:%s" % ("connect" if i else "listen", lan),
                "-device", "virtio-net-pci,netdev=lan,mac=52:54:00:11:22:0%d,disable-legacy=on" % i]))
        try:
            for log in logs:
                wait(lambda: log.exists() and "sshd: listening on port 22" in log.read_text(errors="replace"), 300)
            ssh(0, "net", "10.77.0.1")
            ssh(1, "net", "10.77.0.2")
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
            assert "cluster" not in ssh(0, "lsmod")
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
            print("deploy-test: all passed")
        except Exception:
            for log in logs:
                if log.exists():
                    print(log.read_text(errors="replace")[-1400:])
            raise


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="nos-deploy-") as work:
        main(Path(work))
