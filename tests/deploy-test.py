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
        for m in ["sshd", "nosh", "deploy", "ipcnet", "cluster", "rdb", "control", "vnet", "hv", "nbs-mds", "nbs-cs"]:
            ko = m + ".ko"
            shutil.copy(ROOT / "out/x86_64/modules" / ko, root / "lib/modules" / ko)
        (root / "etc/rc").write_text(("insmod /lib/modules/nosh.ko\ninsmod /lib/modules/deploy.ko\n" if not i else "") +
                                    "insmod /lib/modules/sshd.ko\nsshd start\n")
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
    # The pending IP fits the bound SSH line exactly. The real lease
    # adds a byte, which must fail while both network tickets still work.
    prefix = f"ssh root@10.0.2.2:{guest[1]} {pins[1]} print "
    padding = "x" * (1023 - len(prefix) - len("<pending-ip>"))
    (first / "lease-limit.nosh").write_text(
        'config cluster.toml\nfor host in peers\nrun ssh b "print ' + padding + '${host.ip}"\nend\n')
    (first / "long-ssh.nosh").write_text('run touch /too-early\nrun ssh b "print ' + 'x' * 974 + '"\n')
    (first / "old-disks.nosh").write_text('config nbs.toml\nrun ssh a "nbs devices add vdb1"\n')
    (first / "custom.nosh").write_text(
        "args item:name\nexpect ${item} | version\nexpect missing | version\nrun net\n")
    (first / "lease.nosh").write_text("config cluster.toml\nfor host in hosts\n    expect ${host.ip} | ssh ${host} \"net\"\nend\n")
    (first / "snapshot.nosh").write_text("""run rm /etc/setup/hosts.toml
run ssh b "version"
exec ssh b "version"
""")
    (first / "plain.nosh").write_text("""for peer in peers
    print ${peer.name} literal.ip} ignored.disks
end
""")
    (first / "plain-ip.nosh").write_text("""for node in hosts
    expect ${node.ip} | ssh ${node} "net"
end
""")
    (first / "cleanup.nosh").write_text("""for host in hosts
    run ssh ${host} "touch /scratch-${host.name}"
end
run ssh b "cat"
if exit_code != 0
    let original = exit_code
    run ssh b "missingcleanup"
    if exit_code != 0
        print secondary failure
    end
    run ssh b "rm /scratch-b"
    run rm /scratch-a
    exit ${original}
end
run touch /should-not-exist
""")
    (first / "checked.nosh").write_text("""fn recover
    run missingcommand
    if exit_code == 127
        print handled
    else
        exit 80
    end
    if run stat /absent
        exit 81
    end
end
call recover
if exit_code != 0
    exit 82
end
let result = run version
if exit_code == 0
    assert starts result nos
else
    exit 83
end
run version
if exit_code != 0
    run touch /should-not-exist
end
""")
    (first / "nested.nosh").write_text("""fn inner
    run missingcommand
    run touch /should-not-exist
end
fn outer
    call inner
    run touch /should-not-exist
end
call outer
if exit_code != 0
    print failed
    exit exit_code
end
exit 99
""")
    (first / "unhandled.nosh").write_text("""fn broken
    run missingcommand
end
call broken
run touch /should-not-exist
if exit_code != 0
    exit 0
end
""")
    (first / "terminate.nosh").write_text("""fn stop
    exit 41
end
call stop
if exit_code != 0
    run touch /should-not-exist
end
""")
    (first / "capture.nosh").write_text("""let result = run cat /missing
if exit_code != 0
    let rc = exit_code
    run touch /handled-capture
    exit ${rc}
end
exit 99
""")
    (first / "check-transport.nosh").write_text("""run ssh b "version"
if exit_code != 0
    let rc = exit_code
    run touch /handled-transport
    exit ${rc}
end
exit 99
""")
    (first / "block.nosh").write_text(
        "config vnet.toml\n# Original line numbers must survive expansion.\n"
        "for net in networks\n    expect ${net.name} | vnet list\nend\n\n"
        "for peer in peers\n    run ssh ${peer} \"touch /temporary\"\n"
        "    run ssh ${peer} \"missingcommand\"\n    if exit_code != 0\n"
        "        let rc = exit_code\n        run ssh ${peer} \"rm /temporary\"\n"
        "        exit ${rc}\n    end\nend\nrun touch /should-not-exist\n")
    (first / "ok.nosh").write_text("run touch /committed\nexit 0\nrun missingcommand\n")
    # Deliberately omit the peer's cluster module. The remote join must
    # preserve 127 and revoke its exact invitation without logging a token.
    recipes = ROOT / "build/image/setup"
    join = (recipes / "cluster.nosh").read_text().replace("include common.nosh", "include /lib/setup/common.nosh")
    begin = join.index("    if not row loaded cluster\n")
    end = join.index("    if not row loaded rdb\n", begin)
    assert join.count("let state = run cluster\n") == 1
    join = (join[:begin] + join[end:]).replace(
        "let state = run cluster\n", "call module local cluster\nlet state = run cluster\n")
    (first / "join-fail.nosh").write_text(join)
    # Inject a failure into each shipped recipe after the change. The
    # already plain backend must stay plain, and lan must be sealed again.
    for service, line in [("vnet", "run vnet list"), ("nbs", "run nbs hosts")]:
        body = (recipes / (service + ".nosh")).read_text().replace("include common.nosh", "include /lib/setup/common.nosh")
        body = body.replace("${net.encryption}", "no")
        assert "    " + line + "\nend" in body
        body = body.replace("    " + line + "\nend", "    run missingcommand\nend")
        (first / ("restore-" + service + ".nosh")).write_text(body)
    (first / "override.nosh").write_text("args action:name\nexit 46\n")
    (first / "exec.nosh").write_text("exec missingcommand\nrun touch /should-not-exist\n")
    (first / "words.nosh").write_text(
        'run ssh b "write /phrase before undo after"\n'
        'expect before undo after | ssh b "cat /phrase"\n'
        'run ssh b "rm /phrase"\nrun missingcommand\n')
    (first / "transport.nosh").write_text(
        'if run ssh b "version"\n    exit 0\nelse\n    exit 43\nend\n')
    (first / "invalid.nosh").write_text("run version\ninvalid\n")
    (first / "fail.nosh").write_text("run missingcommand\nrun touch /should-not-exist\n")
    (first / "peer.nosh").write_text("for peer in peers\n    run ssh ${peer} \"missingcommand\"\nend\nrun touch /should-not-exist\n")
    (first / "flow.nosh").write_text("""config vnet.toml
for node in hosts
    if ${node.name} == a
        if run ssh ${node} "stat /etc/net.toml"
            run ssh ${node} "touch /first-${node}"
        else
            exit 81
        end
    else
        if run ssh ${node} "stat /absent"
            exit 82
        else
            run ssh ${node} "touch /other-${node.name}"
        end
    end
    for vmnet in networks
        if expect ${vmnet.name} | ssh ${node} "vnet list"
            run ssh ${node} "touch /net-${node.name}-${vmnet.name}"
        else
            exit $?
        end
    end
end
for peer in peers
    if ${peer.name} != b
        exit 83
    end
    run touch /only-coordinator
    run ssh ${peer} "touch /only-peer"
end
exit 0
run touch /should-not-exist
""")
    (first / "return.nosh").write_text("""for n in hosts
    run ssh ${n} "touch /revert"
end
for node in peers
    if run ssh ${node} "missingcommand"
        exit 0
    else
        let rc = exit_code
        run ssh ${node} "rm /revert"
        run rm /revert
        exit ${rc}
    end
end
run touch /should-not-exist
""")
    (first / "status.nosh").write_text("""if run missingcommand
    exit 1
else
    if $? == 127
        exit 37
    end
    exit 2
end
""")
    (first / "explicit.nosh").write_text(
        "args code:word\nif expect missing | version\n    exit 0\nelse\n"
        "    run touch /return-code\n    exit ${code}\nend\n")
    (first / "lib/test").mkdir()
    (first / "lib/test/base.nosh").write_text("""fn stamp node path text
    run ssh ${node} "write ${path} ${text}"
end
fn reserve path
    run touch ${path}
end
""")
    (first / "lib/test/tools.nosh").write_text("""include base.nosh
fn inspect target
    let response = run ssh ${target} "version"
    let os = word response 1
    assert ${os} == nos
    call stamp ${target} /from-function ${os}
end
""")
    (first / "remote.nosh").write_text("run ssh b \"version\"\n")
    (first / "library.nosh").write_text("""include lib/test/tools.nosh
include /lib/test/base.nosh
let peer = b
call inspect ${peer}
call inspect a
call reserve /keep
run missingcommand
""")
    (first / "lib/test/cycle1.nosh").write_text("include cycle2.nosh\n")
    (first / "lib/test/cycle2.nosh").write_text("include cycle1.nosh\n")
    (first / "lib/test/conflict.nosh").write_text("fn stamp name\nrun version\nend\n")
    (first / "lib/test/side-effect.nosh").write_text("run touch /should-not-exist\n")
    (first / "sensitive").write_text("TEST-CAPTURE-VALUE\n")
    (first / "sensitive.nosh").write_text(
        "let token = run cat /sensitive\nrun ssh b \"stat /${token}\"\n")
    (first / "multi").write_text("version\nrun touch /should-not-exist\n")
    (first / "multi.nosh").write_text("let token = run cat /multi\nrun stat /${token}\n")
    (first / "data.nosh").write_text(
        "let flag = run cat /verb\nassert ${flag} == run\nrun version\n")
    (first / "verb").write_text("run\n")
    library_errors = {
        "cycle": ("include lib/test/cycle1.nosh\n", "include cycle"),
        "conflict": ("include lib/test/tools.nosh\ninclude lib/test/conflict.nosh\n", "duplicate function"),
        "executable": ("include lib/test/side-effect.nosh\n", "expected include or fn"),
        "old-include": ("include lib/test/base.nos\n", "invalid include"),
        "nested-nosh": ("run nosh run setup.nosh\n", "recursive command"),
        "escape": ("include ../lib/test/base.nosh\n", "invalid include"),
        "recursive": ("fn f\ncall g\nend\nfn g\ncall f\nend\ncall f\n", "recursive call"),
        "arity": ("include lib/test/base.nosh\ncall stamp /bad\n", "missing argument"),
        "isolation": ("fn f\nlet x = abc\nend\ncall f\nrun stat /${x}\n", "unknown variable"),
        "unknown": ("run touch /should-not-exist\ncall absent\n", "unknown function"),
        "bad-target": ("run ssh missing \"version\"\n", "unknown host"),
        "dynamic-target": ('let x = run version\nrun ssh ${x} "version"\n', "fixed SSH host"),
        "nested-stop": ('if run version\nelse\nrun ssh b "sshd stop extra"\nend\n', "recursive command"),
        "old-undo": ("do run version undo run reboot\n", "invalid step 'do'"),
        "old-handler": ("fn f\non_error run version\nend\ncall f\n", "invalid step 'on_error'"),
        "orphan": ("if exit_code != 0\nexit 1\nend\n", "immediately follow"),
        "bad-code": ("run version\nif exit_code != abc\nexit 0\nend\n", "unsigned exit code"),
        "bad-cleanup": ("run version\nif exit_code != 0\nrun reboot\nend\n", "recursive command"),
        "not-status": ("let data = run version\nexit ${data}\n", "expected exit"),
        "after-loop": ("for h in hosts\nrun version\nend\nif exit_code == 0\nexit 0\nend\n", "immediately follow"),
        "nested-client": ('run ssh b "ssh a version"\n', "recursive command"),
        "double-wrap": ("run ssh b \"'reboot'\"\n", "ssh <node>"),
        "bad-quote": ('run ssh b "version" extra\n', "ssh <node>"),
        "unsafe-command": ("let text = run version\nrun ${text}\n", "recursive command"),
    }
    for case, (body, _) in library_errors.items():
        (first / (case + ".nosh")).write_text(body + "run touch /should-not-exist\n")
    invalid = {
        "unreachable": "if run version\nexit 0\nelse\nrun reboot\nend",
        "double-else": "if run version\nelse\nelse\nend",
        "unclosed": "for h in hosts\nif run version\nend",
        "bad-exit": "exit 256",
        "bad-negative": "exit -1",
        "unknown-loop": "for h in unknown\nrun version\nend",
        "bad-nesting": "for h in hosts\nfor p in peers\nrun version\nend\nend",
        "out-of-scope": "for h in hosts\nrun version\nend\nrun stat /${h.name}",
        "implicit-target": "remote b run version",
        "old-local": "local run version",
        "old-syntax": "on all run version",
        "deep": "if run version\n" * 17 + "end\n" * 17,
        "oversized": "for h in hosts\n" + "run version\n" * 513 + "end",
    }
    for case, body in invalid.items():
        (first / (case + ".nosh")).write_text("run touch /should-not-exist\n" + body + "\n")

    def ssh(i, cmd, expect="", status=0, forward=True, answers=None):
        result = sp.run(["ssh", "-F", "/dev/null", "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
                         "-o", "ConnectTimeout=10", "-o", "LogLevel=ERROR", "-o", "UserKnownHostsFile=/dev/null",
                         "-o", "StrictHostKeyChecking=no", "-A" if forward else "-a", "-i", ident,
                         "-tt" if answers else "-T", "-p", str(guest[i]), "root@127.0.0.1", cmd],
                        input=answers, env=env, text=True, capture_output=True, timeout=180)
        print("$", cmd, "\n", result.stdout[:1500], result.stderr, flush=True)
        diagnostic = status and cmd.split()[0] in ("ssh", "setup", "nosh")
        assert result.returncode == status, (cmd, result.returncode)
        if cmd == "nosh run checked.nosh":
            assert "step failed (exit 127)" in result.stderr and "nosh: failed" not in result.stderr
        if diagnostic:
            # exec streams the child's stderr before the script reports its location.
            lines = result.stderr.splitlines()
            if cmd == "nosh run /exec.nosh":
                assert lines[0] == "command 'missingcommand' not found", lines
                lines = lines[1:]
            assert "(exit %d)" % status in lines[0], (cmd, result.stderr)
            assert "nos1-" not in result.stderr + result.stdout
            assert "TEST-CAPTURE-VALUE" not in result.stderr + result.stdout
        for part in (expect if isinstance(expect, tuple) else (expect,)):
            assert part in (result.stderr if diagnostic else result.stdout), (cmd, part)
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
                "-netdev", "user,id=lease,net=172.26.109.0/24,dhcpstart=172.26.109.%d" % (i + 15),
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
            ssh(0, "nosh check setup.nosh", ("exec inventory", "exec recipes", "preview only"), forward=False)
            ssh(0, "script run setup.nosh help", status=127)
            ssh(0, "nosh run setup.nos help", "nosh run|check", 2)
            ssh(0, "nosh run setup.nosh help", "setup init", forward=False)
            ssh(0, "nosh check custom.nosh nos", "preview only", forward=False)
            ssh(0, "nosh run ../custom.nosh", "nosh run|check", 2)
            ssh(0, "nosh nosh custom.nosh", "nosh run|check", 2)
            ssh(0, "nosh run", "nosh run|check", 2)
            ssh(0, "cp /override.nosh /etc/setup/setup.nosh")
            ssh(0, "setup plan", "exit 46", 46)
            ssh(0, "rm /etc/setup/setup.nosh")
            ssh(0, "setup", "cancelled", answers="9\rno\r")
            ssh(0, "setup", "a added to hosts.toml", answers="1\ra\rlocal\r")
            assert "missingcommand" not in ssh(0, "nosh check /peer.nosh", "preview only")
            peer = "setup host add b 10.0.2.2:%s" % guest[1]
            ssh(0, peer, pins[1], 1)
            ssh(0, peer + " " + pins[0], "host key verification failed", 1)
            assert "[b]" not in ssh(0, "cat /etc/setup/hosts.toml", "[a]")
            ssh(0, peer + " " + pins[1], "added")
            ssh(0, "setup hosts", "[b]")
            for action in ("check", "run"):
                ssh(0, f"nosh {action} long-ssh.nosh", "command too long after binding", 1, forward=False)
            ssh(0, "stat /too-early", "not found", 1)
            # A general SSH script works before the private NIC has an address.
            ssh(0, "nosh run /remote.nosh", "nos ")
            ssh(0, "nosh run /remote.nosh", "ssh -A", 1, forward=False)
            # No private interface yet. Literal text must never request live data.
            ssh(0, "nosh run plain.nosh", "b literal.ip} ignored.disks", forward=False)
            ssh(0, "nosh check plain-ip.nosh", "preview only", forward=False)
            ssh(0, "cp /etc/setup/hosts.toml /snapshot.toml")
            try:
                # The compiled plan must bind both run and exec to the same peer.
                snapshot = ssh(0, "nosh run snapshot.nosh", ('[b] run ssh b "version"', '[b] exec ssh b "version"'))
                assert sum(line.startswith("nos ") for line in snapshot.splitlines()) == 2
            finally:
                ssh(0, "cp /snapshot.toml /etc/setup/hosts.toml")
            # Adopt an existing ordinary client. Rollback must preserve its lease.
            ssh(0, "dhcp eth2", "172.26.109.15")
            original = ssh(0, "cat /etc/net.toml")
            change = ssh(0, "net private eth2 dhcp stage", "ready").split()[-1]
            ssh(0, "net private eth2 " + change + " undo", "OK")
            assert original == ssh(0, "cat /etc/net.toml")
            ssh(0, "net private eth2 auto", "172.26.109.15")
            ssh(0, "setup", "saved", answers="2\ra\rdhcp\reth2\r")
            ssh(0, "setup ip b dhcp eth2", "saved")
            ssh(0, "setup plan", "dhcp pending")
            # b is booted from the recovered .new file until the first write.
            before = [ssh(0, "cat /etc/net.toml"), ssh(1, "cat /etc/net.toml.new")]
            ssh(0, "nosh check lease-limit.nosh", "preview only")
            ssh(0, "nosh run lease-limit.nosh", ("network provisioning", "command too long after binding"), 1)
            assert before == [ssh(i, "cat /etc/net.toml") for i in range(2)]
            ssh(1, "net private eth2 auto", "has no address", 1)
            ssh(0, "nosh run /lease.nosh", "172.26.109.16")
            ssh(0, "nosh run plain-ip.nosh", "172.26.109.16")
            ssh(0, "setup plan", "172.26.109.")
            for i in range(2):
                ssh(i, "net private eth2 auto", "172.26.109.")
                ssh(i, "net private eth2 10.9.0.1/24 apply", "different", 1)
                assert 'dhcp_eth2 = "private"' in ssh(i, "cat /etc/net.toml", "# management")
            ssh(0, "setup ip a 10.9.0.1/24 eth1", "saved")
            ssh(0, "setup ip b 10.9.0.1/24 eth1", "duplicate private IP", 1)
            ssh(0, "setup ip b 10.77.0.3/30 eth1", "private IPv4", 1)
            ssh(0, "setup ip b dhcp eth9", "saved")
            ssh(0, "setup apply", "unknown network interface", 1)
            assert "10.9.0.1" not in ssh(0, "net")
            # A real failure on b after a has saved and activated its address.
            before = ssh(0, "cat /etc/net.toml")
            ssh(0, "setup ip b dhcp eth3", "saved")
            ssh(0, "setup apply", ("network provisioning", "[b]", "DHCP timeout"), 1)
            assert before == ssh(0, "cat /etc/net.toml")
            ssh(0, "net private eth1 auto", "has no address", 1)
            # Undo refuses to overwrite a subsequent operator edit.
            ticket = ssh(0, "net private eth3 10.79.0.0/31 stage", "ready").split()[-1]
            ssh(0, "append /etc/net.toml # keep-this-comment", "appended")
            ssh(0, "net private eth3 " + ticket + " undo", "refusing rollback", 1)
            ssh(0, "net private eth3 " + ticket + " commit", "OK")
            ssh(0, "cat /etc/net.toml", "keep-this-comment")
            ssh(0, "setup ip b dhcp eth1", "saved")
            ssh(0, "setup check", "configuration checked")
            ssh(0, "setup plan", "vnet create backend 10.77.20.0/24 mtu=1350 encrypt=no")
            assert "10.9.0.1" not in ssh(0, "net")
            failed = ssh(0, "nosh run /join-fail.nosh", ("/join-fail.nosh:", "[b]", "cluster join ${token}"), 127)
            assert "[a] run cluster revoke b ${id}" in failed
            assert "invited" not in ssh(0, "cluster hosts")
            ssh(0, "setup apply", "done")
            for i in range(2):
                ssh(i, "mgmt call rdb list", "control")
                ssh(i, "mgmt call control status", "enabled")
                ip = "10.9.0.%d/24" % (i + 1)
                ssh(i, "net", ip)
                saved = ssh(i, "cat /etc/net.toml", 'dhcp_eth1 = "private"' if i else ip)
                assert "# management" in saved and saved.count("ip_eth1") == (0 if i else 1)
                assert ("dhcp_eth0 = true" if i else 'gw_eth0 = "10.0.2.2"') in saved
            assert lan.acked == {1}
            ssh(0, "setup apply", "done")
            for i in range(2):
                commands = ssh(i, "cat /etc/rc", "ipcnet start").splitlines()
                for line in ["ipcnet start", "insmod /lib/modules/cluster.ko",
                             "insmod /lib/modules/rdb.ko", "insmod /lib/modules/control.ko"]:
                    assert commands.count(line) == 1, (i, line, commands)
            ssh(0, "setup ip b dhcp eth2", "saved")
            ssh(0, "setup apply", "cluster hosts has 10.9.0.2", 1)
            ssh(0, "setup ip b auto eth1", "saved")
            ssh(0, "setup status", "traffic encryption off")
            ssh(0, "vnet list", "plain")
            ssh(0, "setup nbs devices", "[b]")
            ssh(0, "ssh b version", "ssh -A", 1, False)
            ssh(0, "ssh root@10.0.2.2:%s %s version" % (guest[1], pins[0]), "host key verification failed", 1)
            ssh(0, "ssh b version", "nos ")
            ssh(0, 'ssh b "write /quoted several words"', forward=True)
            ssh(1, "cat /quoted", "several words")
            ssh(0, 'ssh a "version"', "nos ", forward=False)
            ssh(0, 'ssh b "version" extra', "ssh <node>", 1)
            ssh(0, 'ssh b "version', "ssh <node>", 1)
            ssh(0, 'ssh b ""', "ssh <node>", 1)
            assert "nosh" not in ssh(1, "lsmod")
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
            for case, (_, diagnostic) in library_errors.items():
                ssh(0, "nosh run /" + case + ".nosh", diagnostic, 1)
            ssh(0, "nosh run /library.nosh", "run missingcommand", 127)
            for i in range(2):
                ssh(i, "cat /from-function", "nos")
            ssh(0, "stat /keep")
            ssh(0, "nosh run /sensitive.nosh", "captured output hidden", 1)
            ssh(0, "nosh run /multi.nosh", "single word", 1)
            ssh(0, "nosh run /data.nosh", "done")
            # An operator copy replaces the builtin for this invocation.
            ssh(0, "cp /lib/setup/nbs.nosh /etc/setup/nbs.nosh")
            ssh(0, "append /etc/setup/nbs.nosh exit 45")
            ssh(0, "setup nbs", ("/etc/setup/nbs.nosh:", "exit 45"), 45)
            ssh(0, "rm /etc/setup/nbs.nosh")
            ssh(0, "nosh run /fail.nosh", ("/fail.nosh:1 [local] step 1/2", "run missingcommand"), 127)
            ssh(0, "nosh run /peer.nosh", ("/peer.nosh:2 [b] step 1/2", 'run ssh b "missingcommand"'), 127)
            ssh(0, "nosh run /exec.nosh", "/exec.nosh:1 [local] step", 127)
            ssh(0, "nosh run words.nosh", "run missingcommand", 127)
            ssh(1, "stat /phrase", "not found", 1)
            ssh(0, "nosh run transport.nosh", "ssh -A", 1, forward=False)
            ssh(0, "nosh run /invalid.nosh", "line 2", 1)
            ssh(0, "nosh check /cleanup.nosh", ("if exit_code != 0", "exit ${original}"))
            out = ssh(0, "nosh run /cleanup.nosh", ('/cleanup.nosh:4 [b]', 'run ssh b "cat"', "failed (exit 2)",
                      'failed (exit 127)', 'run ssh b "missingcleanup"'), 2)
            assert out.index("secondary failure") < out.index('run ssh b "rm /scratch-b"') < out.index('run rm /scratch-a')
            ssh(0, "nosh run checked.nosh", ("handled", "done"))
            ssh(0, "nosh run nested.nosh", "/nested.nosh:2", 127)
            ssh(0, "nosh run unhandled.nosh", "/unhandled.nosh:2", 127)
            ssh(0, "nosh run terminate.nosh", "exit 41", 41)
            ssh(0, "nosh run capture.nosh", "captured output hidden", 1)
            ssh(0, "stat /handled-capture")
            ssh(0, "nosh run check-transport.nosh", "ssh -A", 1, forward=False)
            ssh(0, "stat /handled-transport")
            ssh(0, "nosh run /block.nosh", "/block.nosh:9 [b]", 127)
            ssh(0, "nbs encrypt yes", "traffic encryption on")
            out = ssh(0, "nosh run restore-nbs.nosh", "/restore-nbs.nosh:", 127)
            assert out.index("run nbs encrypt no") < out.index("run nbs encrypt yes")
            ssh(0, "nbs", "traffic encryption on")
            out = ssh(0, "nosh run restore-vnet.nosh", "/restore-vnet.nosh:", 127)
            assert out.index("run vnet encrypt lan no") < out.index("run vnet encrypt lan yes")
            assert "run vnet encrypt backend yes" not in out
            networks = ssh(0, "vnet list").splitlines()
            assert any(line.strip().startswith("lan ") and line.endswith("sealed") for line in networks)
            assert any(line.strip().startswith("backend ") and line.endswith("plain") for line in networks)
            ssh(0, "nbs encrypt no", "traffic encryption off")
            for case in invalid:
                ssh(0, "nosh run /" + case + ".nosh", "line ", 1)
            preview = ssh(0, "nosh check /flow.nosh", ("if a == a", "else", "exit 82"), forward=False)
            assert 'run ssh a "touch /first-a"' in preview and 'run ssh a "touch /other-a"' in preview
            ssh(0, "stat /first-a", "not found", 1)
            result = ssh(0, "nosh run /flow.nosh", "done")
            assert result.index("/net-a-backend") < result.index("/other-b")
            assert "exit 8" not in result and "/should-not-exist" not in result
            ssh(0, "stat /first-a")
            ssh(1, "stat /other-b")
            ssh(0, "stat /only-peer", "not found", 1)
            ssh(1, "stat /only-peer")
            ssh(0, "stat /only-coordinator")
            ssh(1, "stat /only-coordinator", "not found", 1)
            for i, host in enumerate(["a", "b"]):
                for net in ("lan", "backend"):
                    ssh(i, "stat /net-" + host + "-" + net)
            out = ssh(0, "nosh run /return.nosh", ("/return.nosh:11 [a]", "exit 127"), 127)
            assert out.index('run ssh b "rm /revert"') < out.index("run rm /revert")
            for i in range(2):
                ssh(i, "stat /revert", "not found", 1)
            ssh(0, "nosh run /status.nosh", "exit 37", 37)
            ssh(0, "nosh run /explicit.nosh 42", "exit 42", 42)
            ssh(0, "stat /return-code")  # no implicit cleanup on explicit exit
            ssh(0, "nosh run /ok.nosh", "done")
            ssh(0, "stat /committed")
            for i, host in enumerate(["a", "b"]):
                ssh(i, "stat /scratch-" + host, "not found", 1)
                ssh(i, "stat /should-not-exist", "not found", 1)
            ssh(1, "stat /temporary", "not found", 1)
            assert "eth0" not in ssh(0, "nosh run /custom.nosh nos", "/custom.nosh:3", 1)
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
            ssh(0, "cp /lib/setup/disks.nosh /copy.nosh")
            for path in ["disks.nosh", "/lib/setup//disks.nosh", "/lib/setup/./disks.nosh", "/copy.nosh", "/old-disks.nosh"]:
                ssh(0, "nosh check " + path, "setup disks confirm", 1, forward=False)
            ssh(0, "nosh check /copy.nosh confirm", "nbs devices add part:", forward=False)
            preview = ssh(0, "setup --dry-run disks confirm", "preview only")
            assert preview.count("nbs devices add part:") == 2
            ssh(0, "setup apply", "initialization is separate")
            assert "part:" not in ssh(0, "nbs devices")
            group, host, incarnation = ssh(0, "nbs member store").split()
            other, peer_name, peer_id = ssh(1, "nbs member store").split()
            assert group == other and (host, peer_name) == ("a", "b") and incarnation != peer_id
            ssh(1, "nbs member wrong", "expected NBS cluster", 1)
            ssh(0, "nbs devices add vdb1 cluster=" + "0"*32, "cluster ID changed", 1)
            assert "part:" not in ssh(0, "nbs devices")
            ssh(0, "setup disks confirm", "in the metadata")
            assert ssh(0, "nbs devices").count("part:") >= 2
            for i in range(2):
                ssh(i, "poweroff")
                procs[i].wait(timeout=45)
            # Reboot b on an isolated DHCP segment outside RFC 1918.
            machines[1] = [arg.replace("172.26.109.", "198.51.100.") if isinstance(arg, str) else arg
                           for arg in machines[1]]
            boot()
            for i in range(2):
                ssh(i, "net private eth1 auto", "10.9.0.%d/24" % (i + 1))
            ssh(0, "net private eth2 auto", "172.26.109.15")
            ssh(1, "net private eth2 auto", "has no address", 1)
            assert "198.51.100.16" not in ssh(1, "net", "private DHCP")
            ssh(0, "setup hosts", "[b]")
            # A general SSH script works before the private NIC has an address.
            ssh(0, "nosh run /remote.nosh", "nos ")
            ssh(0, "nosh run /remote.nosh", "ssh -A", 1, forward=False)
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
