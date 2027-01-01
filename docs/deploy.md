# Deploying from one nos host

Run `setup` in a terminal on the first host to pick an operation, or
`setup help` for the command list. The installer loads three modules
from `/etc/rc` on a fresh system.

| Module | What it provides |
|---|---|
| `nosh.ko` | `nosh run` and `nosh check`. Local scripts work with this module alone. |
| [`sshd.ko`](sshd.md) | The SSH server and the `ssh` shell command. |
| `deploy.ko` | `inventory` for configuration, `recipes` for checked service deployments and `setup` as a shortcut for `nosh run setup.nosh`. |

Only the coordinator needs the deployment files. A peer needs SSH,
the administrator's Ed25519 public key in `/etc/ssh/authorized_keys`
and the service commands the scripts invoke. After a kernel upgrade
that keeps an older `/etc/rc`, load `insmod nosh` and `insmod deploy`
and add the missing module loads to `/etc/rc` for future boots.

## Connect

From the administrator's machine run `ssh -A root@192.0.2.11`. Only
forward to a trusted coordinator, preferably with a dedicated agent
holding just the login identity. On the coordinator run

```text
setup init
setup host add nos1 local
setup host add nos2 192.0.2.12
setup hosts
ssh nos2 "net"
```

Compare the offered fingerprint with `sshd` on the second host's console
before accepting it. Noninteractive use requires the verified
`SHA256:...` after the address. The probe checks the server's signature
and ends before login. A second connection checks the pinned key and
tests login before saving the host. `setup hosts` tests all logins.

`/etc/setup/hosts.toml` contains just the management connections. Use
one `local` entry and a distinct name, endpoint and key for every peer.
An optional `via = "eth0"` selects an outgoing interface on the first
host. The default is the interface accepting the administrator's SSH
session. Update the endpoint if a management DHCP lease changes.

```toml
[nos1]
address = "local"

[nos2]
address = "192.0.2.12"
fingerprint = "SHA256:REPLACE_WITH_VERIFIED_FINGERPRINT"
```

For a single command without an inventory, use
`ssh root@192.0.2.12 SHA256:<fingerprint> "version"`. Add `nic=eth2` after
`ssh` to choose another interface. The client runs one command, with
no terminal or input. It accepts up to 128 KiB of output in three minutes.
If the initial TCP connection fails in under a second, the client can
retry the connection once before the SSH handshake. A command that may
have reached the peer is never replayed automatically.

Write a multiword command inside a single pair of double or single
quotes. The client also accepts the unquoted remainder of the line.
The destination can be a named node or a pinned endpoint. The alias
`local` and the inventory entry with `address = "local"` execute on the
coordinator without a connection.

Agent access ends with the original session. Only the key used to log in
can sign a second login. The client checks the pinned Ed25519 host key and
its signature before asking the agent. It never requests forwarding at
the destination. The agent protocol is internal to the session.

## Management and private addresses

Each host keeps its own [network configuration](install.md#the-network)
in `/etc/net.toml`. Choose the management interface at installation.
For example, the following host uses DHCP for SSH and a static address
on its private LAN.

```toml
default = "eth0"
dhcp_eth0 = true
ip_eth1 = "10.77.0.1/24"
```

The second host can independently use a static management address
and DHCP on the private LAN.

```toml
default = "eth0"
ip_eth0 = "192.0.2.12/24"
gw_eth0 = "192.0.2.1"
dns = "192.0.2.53"
dhcp_eth1 = "private"
```

You can leave the private interface unconfigured at installation.
Use `net` on each host to identify the private port. Pick the actual
10 Gbit/s port on each machine. On the coordinator, save the desired
private configuration and review it before applying.

```text
setup ip nos1 10.77.0.1/24 eth1
setup ip nos2 dhcp eth1
setup check
setup plan
setup apply
```

These commands work before choosing a cluster name. A static address
needs a prefix, including `/31` on a point-to-point link. Use RFC 1918
addresses in a subnet separate from management and VM networks. Keep
static addresses out of the dynamic pool. Reserve the private DHCP
addresses by MAC for the lifetime of the cluster. Cluster membership
records IP addresses. A later `setup apply` checks them against the
coordinator's active registry and stops if they have changed.

The same choices appear in `/etc/setup/cluster.toml`. Add `name` to
include cluster creation in `setup apply`.

```toml
name = "production"
interface = "eth1"
mode = "auto"

[nodes]
nos1 = "10.77.0.1/24"
nos2 = "dhcp"

# [interfaces]
# nos2 = "eth2"
```

* `interface` defaults to `eth1`. `[interfaces]` overrides it by host.
* `mode` defaults to `"auto"`, which reads an existing private address
  and fails if the interface is empty. Set `mode = "dhcp"` to request
  DHCP for every host without a `[nodes]` override.
* `setup ip` edits the coordinator's file. During application, a
  missing private address is configured on the host and saved in its
  `/etc/net.toml`. DHCP needs a lease before saving. Setup refuses the
  default interface, a conflicting live or saved address or mode, and
  overlapping connected subnets. It preserves the management gateway
  and DNS. Only the default interface can supply a DHCP resolver.
  Applying `dhcp` upgrades an existing ordinary client and saves
  `dhcp_ethN = "private"`. The client checks the entire offered subnet
  at boot and on renewal. Use `auto` to inspect an existing address
  without changing its DHCP policy.
* To inspect a single host use `net private eth1 auto`. To preview
  a new assignment use `net private eth1 dhcp` or
  `net private eth1 10.77.0.1/24`. Add `apply` to activate and save.

## Services

Deploy each service independently with these shortcuts. They save the
settings and apply the named service, including its private network
prerequisites. The panel runs only on the coordinator.

```text
setup cluster production --nic eth1
cluster hosts
setup vnet internal 10.100.0.0/24
ssh nos2 "vnet list"
setup nbs storage
nbs hosts
setup status
```

Alternatively edit the corresponding files in `/etc/setup`. Omit
services you do not need. `setup check` verifies configuration, logins,
private network settings, selected device IDs and required panel files.
`setup plan` also shows expanded steps. Both are read-only and can
report a pending DHCP lease. `setup --dry-run apply` expands offline
without contacting peers. `setup apply` checks every host before
assigning addresses, resolves leases and then runs the configured
services in order. Each recipe specifies its own [error handling](#explicit-cleanup).
Fix an error and repeat to resume. Removing an entry does not delete
a deployed service.

* `cluster.toml` starts ipcnet on each specified interface, initializes
  the registry and joins peers with their own ipcnet keys. Invitations
  go directly to the joining node. Keep the host names stable. The
  recipe also loads RDB and control on every host and saves their boot
  commands. To [create the control database](nosctl.md#rdb-deployment)
  use nosctl after joining.
* `vnet.toml` specifies the [VNet](vnet.md) group and VM networks. With
  no group name, the first network names the group. Encryption defaults
  to true and MTU to 1400. Each network can override either value.
  The recipe loads hv on all nodes. The default firewall denies inbound
  traffic. Grant only the access your VMs need.

```toml
name = "fabric"
encryption = true
mtu = 1400

[networks.internal]
subnet = "10.100.0.0/24"

[networks.backend]
subnet = "10.200.0.0/24"
mtu = 1350
```

* `nbs.toml` specifies [NBS](nbs.md) and its dedicated storage. Traffic
  encryption defaults to true. `setup nbs devices` shows `lsblk` across
  the hosts. `setup nbs add nos1 md1` saves the stable device ID on the
  coordinator. You can select multiple devices on a host.

```toml
name = "storage"
encryption = true

[devices]
# nos1 = ["disk:md-...", "part:..."]
```

**Device initialization is separate.** `setup apply` leaves selected
disks alone. Verify that each device is dedicated and empty, inspect
`setup --dry-run disks confirm`, then run `setup disks confirm`.
This writes NBS metadata and never requests `wipe`. The recipe checks
the store name, cluster ID, host name and active member ID on every
host against the coordinator before the first addition. Each addition
also carries the expected cluster ID.

Keep the header `config disks nbs.toml` when copying this recipe.
`nosh check /copy.nosh confirm` previews a copy. Both preview and
execution require `confirm` regardless of the path. Other scripts
cannot issue `nbs devices add` directly or through `ssh` or `rc add`.

* `panel.toml` with `enabled = true` includes the panel in `setup apply`.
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

The [nosh reference](nosh.md#conditions-and-exit) explains how to
test a command's result, preserve the original status across cleanup
and return it to the caller. A failed recipe stops `setup apply`.
The diagnostic identifies the source file, line, node, step and status.
For example, a missing command on the second host returns 127.

```text
nosh: failed (exit 127): /check.nosh:3 [nos2] step 3/3 (run ssh nos2 "missingcommand"): ssh: failed (exit 127): command 'missingcommand' not found
```

Read the last result with `echo $?` in a [terminal](shell-commands.md#exit-status).
Boot continues through failures in `/etc/rc` so later services can still start.

## Explicit cleanup

Recipes can place an [explicit cleanup branch](nosh.md#explicit-cleanup)
next to an operation that needs recovery. If connectivity is lost or the
coordinator reboots, inspect `setup status` and the affected hosts
before resuming.

The deployment recipes and setup checks have additional safeguards.

* Private addresses are staged across the inventory. If assigning or
  validating them fails, setup asks hosts that returned a change ticket
  to restore their previous `/etc/net.toml` and interface state. It refuses
  to overwrite a changed file or address. A ticket expires in ten minutes.
  Once network setup succeeds, the addresses stay in place for services
  that bind them.
* A failed `join` attempts to revoke only the invitation issued by that
  step. An accepted member stays in the cluster. Check `cluster hosts`
  if the join reply or the revocation failed.
* If the current recipe turned off encryption on an existing VNet or
  NBS group, a later error requests encryption again. An already matching
  configuration needs no change.
* Successful earlier recipes, service configuration, loaded modules,
  cluster membership, new networks, panel jobs and device metadata can
  remain. The cleanup branches leave membership and storage intact.

## Writing a script

Start with the [nosh language guide](nosh.md) for a local example,
[functions and imports](nosh.md#functions-and-include) and
[status checks](nosh.md#conditions-and-exit). The following details
apply to scripts that use deployment settings.

The menu, confirmation prompts, action selection and service order
are in [setup.nosh](../build/image/setup/setup.nosh). For example,
`setup plan` runs `nosh run setup.nosh plan`. To change the menu,
copy the file to `/etc/setup/setup.nosh`, edit it and run
`nosh check setup.nosh`. Use `setup --dry-run apply` for an offline
preview of the configured services. Device initialization requires a
separate `setup disks confirm`.

The menu uses [variadic arguments](nosh.md#file-structure-and-arguments)
to route command-line options. With a terminal and no arguments, it
prompts the operator and asks for confirmation before applying changes.
`exec` hands control to `inventory` or `recipes` and returns its status.

The installer and VM disks put recipes, libraries and examples in
`/lib/setup`. To customize `setup cluster`, copy `/lib/setup/cluster.nosh`
to `/etc/setup/cluster.nosh` on the coordinator and edit it. Use
`setup --dry-run cluster` to review the expanded steps. The next run
reads the files again. The same applies to shared libraries such as
`common.nosh`. Treat these files as root code.

For each setup file, the local copy in `/etc/setup` takes precedence over
`/lib/setup`. If both are missing, the running deployment module supplies its
bundled copy. A syntax error in a local copy stops deployment.
`setup init` fills missing files in `/lib/setup`. After `bootctl`
updates the module, review existing recipes and overrides too.

The previous `/etc/setup/hosts` remains readable until `hosts.toml`
exists. Move each field to the corresponding file before using
`setup host add` or `setup ip` on such a host.

To customize a recipe, save a copy elsewhere and run it using
`nosh run /path/to/recipe.nosh`. A `config` header loads the corresponding
settings and handles private addressing like `setup`. Use
`nosh check /path/to/recipe.nosh` to inspect it. For example,
after creating the cluster, check each private IP and VM network.

```text
config vnet.toml

for host in hosts
    expect -- node | ssh ${host} "cluster"
    expect ${host.ip} | ssh ${host} "net"
    for net in networks
        expect ${net.name} | ssh ${host} "vnet list"
    end
end
```

An ordinary script can also take positional arguments. Save this as
`/check.nosh` and run `nosh run /check.nosh lan` on the coordinator.
`nosh check /check.nosh lan` shows both arms of each conditional
without logging in or executing any commands.

```text
args network:name

for peer in peers
    if expect ${network} | ssh ${peer} "vnet list"
        run ssh ${peer} "version"
    else
        exit $?
    end
end
run cluster hosts
```

### Recipe inputs

The [loop reference](nosh.md#loops) lists all fields. A loop binds
data only. Use `run ssh ${host} "version"` for the selected host and
`run version` for the coordinator. The deployment adapter checks the
host list and pins the same destinations throughout the invocation.
The `local` destination works without an agent.

| File in `/lib/setup/` | Inputs and work |
|---|---|
| [setup.nosh](../build/image/setup/setup.nosh) | Menu, confirmations and service order |
| [common.nosh](../build/image/setup/common.nosh) | Shared `module`, `persist` and `add` functions |
| [cluster.nosh](../build/image/setup/cluster.nosh) | `cluster.toml`, node addresses, IPC, invitations and joins |
| [vnet.nosh](../build/image/setup/vnet.nosh) | `vnet.toml`, its `networks` table, MTU and encryption |
| [nbs.nosh](../build/image/setup/nbs.nosh) | `nbs.toml`, service membership and traffic encryption |
| [disks.nosh](../build/image/setup/disks.nosh) | Devices in `nbs.toml`. Checks all members before initializing any device. Requires `setup disks confirm`. |
| [panel.nosh](../build/image/setup/panel.nosh) | `panel.toml`, local panel bundle and password file |

In service recipes `${name}` is the configured group name. The NBS
`${encryption}` and per-network `${net.encryption}` expand to `yes`
or `no`. The coordinator supports up to 16 hosts. Only the coordinator
needs the recipe files and `hosts.toml`.
