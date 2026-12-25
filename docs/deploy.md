# Deploying from one nos host

The [SSH module](sshd.md) registers `ssh`, `script` and `setup`. The
installer puts editable recipes under `/etc/setup`. An install or update
through `nos-install` leaves files already there alone. A kernel-only
update does not populate this directory. Copy `build/image/setup/*` to it
if upgrading a machine without the recipes. VM disks carry them too.
Load `sshd` on a console if it is not in the boot script.

## Connect

Use the same Ed25519 public key in each node's `/etc/ssh/authorized_keys`.
Check each server's host key fingerprint from its console with `sshd`, or
through a connection whose host key you already verified. On the first
host only, edit `/etc/setup/hosts` using `hosts.example` as a guide.

```text
nos1 eth2 10.77.0.1 local
nos2 eth2 10.77.0.2 192.0.2.12 SHA256:<verified fingerprint>
```

The first row names the local host. The next rows give the host name,
cluster interface, cluster IPv4 address, SSH endpoint (IPv4, optional
`:port`) and SSH host fingerprint, one field each. A final field may
give a device ID for NBS. Use unique names, addresses and keys. The
SSH endpoint can be the public management address on eth0. If it equals
the cluster address, SSH uses the first row's interface. The server
must listen on the receiving interface. Configure the private addresses
in [net.toml](install.md) and check reachability before joining.

From the administrator's machine, with the login key in a trusted agent,
run `ssh -A root@192.0.2.11`. Only forward to a host you trust, preferably
with a dedicated agent holding just this identity. On that host run

```text
ssh nos2 version
setup --dry-run cluster lab
setup cluster lab
cluster hosts
setup vnet lan 10.77.10.0/24
ssh nos2 vnet list
setup nbs store
nbs hosts
```

For a single command without an inventory, use
`ssh root@192.0.2.12 SHA256:<fingerprint> version`. Add `nic=eth2` after
`ssh` to choose another interface. The client runs one command, with
no terminal or input. It accepts up to 128 KiB of output in three minutes.
Agent access ends with the original session. Only the key used to log in
can sign a second login. The client checks the pinned Ed25519 host key and
its signature before asking the agent. It never requests forwarding at
the destination. The agent protocol is internal to the session.

## What changes

* `cluster` loads ipcnet on each specified interface, initializes the
  registry and joins peers with their own ipcnet keys. Invitations are
  passed directly to the joining node. Keep the host names stable.
* `vnet` creates a [VNet](vnet.md) group and its first network with the
  same name, encrypted tunnels and MTU 1400. It loads hv on all nodes.
  For further networks use `vnet create`. The default firewall denies
  inbound traffic. Grant only the access your VMs need.
* `nbs` creates [NBS](nbs.md) with its default encryption. No device is
  added. For storage, check `lsblk` and `nbs devices` on every host and
  append the stable `part:UUID` or `disk:ID` of a dedicated empty device
  to each inventory row. Review `setup --dry-run disks confirm`, then use
  `setup disks confirm` to initialize those devices. The recipe never
  passes `wipe`. This step writes metadata.
* `setup panel` acts locally. It requires virtualization support, a
  release with `/lib/panel/bundle`, and the scrypt hash in
  `/etc/api/panel.pass` as made by [the installer](install.md#the-management-panel).
  It enables hv, starts the host API and requests the panel VM. Follow
  `mgmt job <id>` and `api panel` to see when it is ready. Job submission
  does not imply the VM has finished booting.

For a fresh panel password on an installed host, create the hash on
the administrator's machine in a private directory. Save the printed
password. Upload only `panel.pass` with SFTP to `/etc/api/`, making
the directory if needed. Keep an existing hash for an existing panel.

```python
import base64, hashlib, secrets
password = secrets.token_urlsafe(18)
salt = secrets.token_bytes(16)
key = hashlib.scrypt(password.encode(), salt=salt, n=32768, r=8, p=1,
                     maxmem=67108864, dklen=32)
with open("panel.pass", "x") as f:
    print("scrypt", 32768, 8, 1, base64.b64encode(salt).decode(),
          base64.b64encode(key).decode(), sep="$", file=f)
print(password)
```

Boot commands are appended once to `/etc/rc`. Check membership and
wait for replication after changes. Two voters require both nodes for
quorum. Use three voters to tolerate losing one.

## Exit codes

An SSH command reports the task's exit code. `run` and `expect` stop
the script on a nonzero result and propagate it through remote steps.
A failed expectation is itself an error. For example, a missing command
on the second host returns 127 on the administrator's machine.

| Code | Meaning |
|---|---|
| 0 | Success or a legacy handler that only prints diagnostics |
| 1 | Operation failed, including an unmet expectation |
| 2 | Invalid arguments on commands that distinguish usage errors |
| 125 | Could not start the task or allocate its output buffer |
| 127 | Unknown command |

Handlers can return other codes. Text-only legacy handlers still need
an explicit `expect` when their output determines success. Boot continues
through failures in `/etc/rc` so later services can still start.

## Writing a script

Save this as `/check.nos` and run `script /check.nos lan` on the first
host. Use `script --dry-run /check.nos lan` to inspect the expansion.

```text
# Check the network on every host
args network:name
hosts
on all expect ${network} | vnet list
on peers run version
run cluster hosts
```

* Blank lines and lines beginning with `#` are ignored. An optional
  `args` declares positional arguments. Types are `word` (letters,
  digits, dot, underscore, hyphen, colon and slash), `name` (lowercase
  letters, digits and hyphen), `subnet` (aligned IPv4 network) or
  `confirm` (the literal word). Expansion uses `${name}`.
* `hosts` reads the inventory. Before running any steps it checks every
  login and configured address. A preview only parses and expands.
  `on all`, `on peers` and `on <host>` select nodes in file order.
  Unqualified steps run locally. Per-host values are `${host}`,
  `${nic}`, `${ip}` and `${disk}`.
* `run <command>` invokes a nos command. `expect <text> | <command>`
  also requires a literal substring in its output. Use it when output
  is the only success indication. The first failure stops the script
  with its line and node. Steps already completed remain in effect.
* The bundled files show the additional operations. `module` loads and
  persists a module. `ipc` checks the identity and interface. `group`
  initializes a service. `join` and `add` operate from the coordinator
  for each selected peer. `network` creates or checks the named subnet.
* Limits are 16 hosts, 32 KiB of source, 256 expanded steps, 1024 bytes
  per line and 64 KiB total expanded text. Treat scripts as administrator
  code. The preview and execution log contain expanded arguments.
  Keep secrets out of scripts, arguments and inventory.
