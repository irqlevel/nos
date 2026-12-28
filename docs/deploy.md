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
dhcp_eth1 = true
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
  go directly to the joining node. Keep the host names stable.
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
This writes NBS metadata and never requests `wipe`.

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

Every command waits for its task locally or over SSH. A nonzero
status stops execution by default. A command in an [if statement](#conditions-and-exit)
or an explicit [status check](#explicit-cleanup) can handle the failure. The diagnostic on
stderr includes the original file and line, host, step number in the
expanded recipe, operation and exit code. A failed `expect` returns 1
if the command succeeded but the expected text is missing. Otherwise
the command's own status wins, even if its output matches.

For example, the second host is missing a command. The first two steps
completed. The administrator's SSH client receives 127.

```text
nosh: failed (exit 127): /check.nosh:3 [nos2] step 3/3 (run ssh nos2 "missingcommand"): ssh: failed (exit 127): command 'missingcommand' not found
```

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Operation failed, including an unmet expectation |
| 2 | Invalid arguments on commands that distinguish usage errors |
| 125 | Could not start the task or allocate its output buffer |
| 127 | Unknown command |

Handlers can return other codes. Read the previous result with
`echo $?` in a [terminal](shell-commands.md#exit-status).
Boot continues through failures in `/etc/rc` so later services can still start.

## Explicit cleanup

Write `if exit_code != 0` immediately after the operation that may
fail. The check and the cleanup are ordinary steps in the preview.
For example, reserve a new marker path on a peer and remove it if the
health check fails.

```text
run ssh nos2 "touch /deploy-check"
expect -- node | ssh nos2 "cluster"
if exit_code != 0
    let original = exit_code
    run ssh nos2 "rm /deploy-check"
    if exit_code != 0
        print Check /deploy-check on nos2
    end
    exit ${original}
end
```

The interpreter reports each failing command with its location and
status. Saving the code before cleanup lets the script return the first
failure even if cleanup has a different result. Handle a cleanup error
explicitly too. An unchecked cleanup error ends the script immediately.

Use `if exit_code == 0`, `if exit_code != 0` or compare with a specific
unsigned code. The test applies to the immediately preceding `run`,
`expect`, `let`, `assert` or `call` in the same block. It consumes that
statement's failure and runs the matching branch. Use `exit exit_code`
to propagate it immediately. On failure a captured result is unavailable.
A failed command inside a checked function skips the remainder of the
call and reaches the caller's check. A closer check inside the function
takes precedence. A normal return from a function is success. An explicit
`exit` or `exec` always ends the whole script.

The interpreter never schedules cleanup on its own. If a node becomes
unreachable or the coordinator reboots, inspect `setup status` and the
affected hosts before resuming.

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

The nos shell interpreter, **nosh**, runs files with the `.nosh` extension.
Save a file such as `/myscript.nosh` and use the following commands.

```text
nosh check myscript.nosh
nosh run myscript.nosh
nosh run /myscript.nosh
```

A bare name ending in `.nosh` is looked up in `/etc/setup`, `/lib/setup`
and `/`, in that order. An absolute path opens that exact file.
`check` expands both branches and validates command forms, imports
and cleanup instructions offline. It cannot verify live services or
the exit status of a command. `run` performs the checks and executes.

The menu, confirmation prompts, action selection and service order
are in [setup.nosh](../build/image/setup/setup.nosh). For example,
`setup plan` runs `nosh run setup.nosh plan`. To change the menu,
copy the file to `/etc/setup/setup.nosh`, edit it and run
`nosh check setup.nosh`. Use `setup --dry-run apply` for an offline
preview of the configured services. Device initialization requires a
separate `setup disks confirm`.

The menu uses the same language as other scripts. `args ...argv` accepts
up to 32 words. `${argv}` expands to the list, `${argv.count}` to its length,
and `${argv.1}` to the first word. A missing position expands to `-`.
`quiet` hides the normal trace during execution. `print` displays a line.
`let choice = ask Select:` reads a line from the terminal and returns
`-` on empty input. `exec` passes input and both output streams to one
command and ends the script with its exit code. For example,
`exec inventory hosts` checks the logins and forwards its output.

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

### Functions and include

`include` loads functions. Place imports and `fn` declarations after the
optional `args` or `config` header and before executable statements.
For example, save this as `/checks/version.nosh`.

```text
fn check-version node expected
    let report = run ssh ${node} "version"
    let system = word report 1
    assert ${system} == ${expected}
end
```

Save the caller as `/audit.nosh`. Only the coordinator needs both files.

```text
include checks/version.nosh

let target = nos2
call check-version ${target} nos
let report = run ssh ${target} "version"
assert starts report nos
```

* An import is relative to the importing file or an absolute path.
  Nested imports work. Each library is read once per script. Libraries
  can contain other imports and functions. Top-level commands in a
  library, duplicate function definitions and include cycles are errors.
* `run` starts a shell command in its own task, waits and checks the
  exit status. `let x = run version` captures the output.
* `call` invokes a script function with positional arguments. Its body
  expands into the caller's plan. Only the commands inside start tasks.
  Use `${parameter}` in its body. A final `...line` accepts the remaining
  words. Locals expire at the end of their block or function. Recursive
  calls are rejected before execution.
* `run ssh nos2 "version"` invokes the shell's SSH client. The
  destination must be known during planning. The checked endpoint and
  fingerprint stay fixed during execution, including cleanup. A captured
  value cannot choose the host or executable.
* `require file /path` declares a nonempty local file prerequisite.
  Setup checks it before changing the network. A dry run is offline.

### Variables and checks

`let key = word report 1` binds a value for the rest of the block.
Names cannot be reassigned in the same scope. A literal value is a
single word. `let report = run version` captures output silently and
still checks the command status. Use the variable name directly for
predicates and selectors, and `${key}` to insert a word into a command.

| Expression | Result |
|---|---|
| `let entry = row report nos2 node` | First line whose first words exactly match the given words |
| `let addr = word entry 5` | Fifth whitespace-separated word, counting from one. `last` selects the final word |
| `let token = after reply cluster join` | First word after the literal marker |
| `let key = hex reply 64` | First complete line of 64 hexadecimal digits |
| `if row report nos2 node` | A matching row exists |
| `if line report ipcnet start` | An entire trimmed line matches |
| `if contains report -- serving` | The text occurs anywhere in the output |
| `if starts report nos` | The output starts with the text |

A missing field fails the step. `not` negates a test. `assert` uses
the same tests as `if` and stops on failure. The interpreter checks
commands before dispatch and allows only a single safe word from
captured output in an argument. It never evaluates captured text as
script code. Logs retain placeholder names and suppress the output of
commands using captured words. Keep secrets out of literal script text,
arguments, inventory and commands that explicitly save them to files.

### Loops

`for <variable> in <collection>` executes the whole block for one item
before advancing to the next. End each loop with `end`. A collection
with no items runs no commands. Plain SSH loops need only the host inventory.
Requesting `${host.ip}` also checks the configured private addresses.
A `config` recipe uses setup's service and network preflight.
A loop binds variables only. Even in a peer loop, `run version` runs
on the coordinator. Use `run ssh ${peer} "version"` for that peer.

| Example | Items and values |
|---|---|
| `for host in hosts` | The coordinator first, then peers in inventory order. Use `${host.name}`, `${host.nic}` or `${host.ip}`. |
| `for peer in peers` | Only remote hosts. `${peer}` is shorthand for `${peer.name}`. |
| `for net in networks` | The networks in `vnet.toml`, with `${net.name}`, `${net.subnet}`, `${net.mtu}` and `${net.encryption}`. |
| `for disk in host.disks` | Inside a host loop, each selected NBS device on that host. `${disk}` is the stable ID. |

Variable names are local to the loop. Use different names when nesting
loops and iterate over a collection only once at a time. To select a
specific host, test `if ${host.name} == nos2` inside a host loop.
Use separate loops when all hosts must pass a check before the first
host is changed. The disk recipe checks every member in one loop and
initializes selected devices in a second loop.

### Conditions and exit

* `if run <command>` tests the command's status. Zero selects the
  first branch. Any other command status selects the optional `else`
  branch. End the conditional with `end`. The test captures its output.
  SSH connection and authentication failures bypass this kind of
  condition. Use an explicit status check after `run ssh` to handle them.
* `if expect <text> | <command>` also requires a literal substring in
  the output. For example, `if expect -- node | cluster` checks whether
  the target is a member. An unchecked `run` or `expect` stops on failure.
* `if <word> == <word>` and `if <word> != <word>` compare two single
  words after variable expansion. A match for the requested comparison
  sets the status to 0, otherwise 1. Use `if $? == 127` inside `else`
  to identify a missing command.
* `exit 0` ends the whole current script successfully, even inside a
  loop. `exit 1` through `exit 255` fail the script. `exit`, `exit exit_code`
  and `exit $?` propagate the current status, initially zero. A new
  command replaces it. Use [a saved code](#explicit-cleanup) to keep
  the original status across commands. Reaching the end means success.
* A failed recipe stops `setup apply`. A successful recipe lets it
  continue with the next configured service. The interpreter checks the
  syntax of all branches before the first command.

### Arguments and limits

* Blank lines and lines beginning with `#` are ignored. An optional
  `args` header declares positional arguments. Types are `word` (letters,
  digits, dot, underscore, hyphen, colon and slash), `name` (lowercase
  letters, digits and hyphen), `subnet` (aligned IPv4 network) or
  `confirm` (the literal word). Expansion uses `${name}`.
* In a `config` recipe, `${name}` names the group and `${encryption}`
  selects NBS encryption. Encryption values expand to `yes` or `no`.
* `common.nosh` defines `module`, `persist` and `add`. `cluster.nosh`
  defines `ipc` and `join`. `vnet.nosh` defines `network`. These are
  functions written in the same language as the examples above.
* Limits are 16 hosts, 16 nested blocks including calls, 128 functions,
  32 files with up to 32 KiB each and 128 KiB combined, 1024 expanded
  instructions including branch markers, 1023 bytes per line, 64 KiB
  of expanded text and 256 KiB for captured values.
