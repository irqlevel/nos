# nosctl for a NOS cluster

**Design, 2026-12-30.** Ship one command with every NOS release. From
Linux or macOS an operator can see every node and VM, configure a host,
move a running VM, manage its network and disks, and add or retire a node.
The examples below are the target interface.

**First release.** Ship the [standalone binaries](#a-standalone-client-in-every-release),
connect to [each node's existing API](#control-plane-on-each-node) and
operate VMs across an existing cluster. Add [join and removal](#cluster-lifecycle)
in stages as the safety checks become available. Start [reconciliation](#resource-reconciliation)
with explicit comparisons and changes. Continuous VM management needs
its own owner and fencing. See the [milestones](#delivery-order-and-acceptance).

**Implementation, 2027-01-01.** See the [operator guide](../docs/nosctl.md)
for current commands. The native client, release workflow, confirmed
inventory and guarded VM lifecycle are implemented. The boot ID is in
`system.info` so API module reloads preserve it. For existing clusters use
the current client with updated kernel, cluster and hv modules. Fresh
hosts can use [installer enrollment](../docs/install.md#a-host-for-nosctl)
and [cluster bootstrap](../docs/nosctl.md#first-host-and-additional-nodes)
to initialize and bind the registry and control database together. Group
commands discover a member automatically and support `--via` to pin it.
VM creation accepts a CPU profile, wide inventory includes IPs and port
forwards, and migration can infer the source by name and UUID. Join,
conditional invitation revocation and runtime log level diff/apply work. [RDB](rdb.md) provides the shared operation journal,
temporary VM admission claims, durable reservations for managed VMs and
[sharded transactions](../docs/nosctl.md#sharded-databases). NBS images,
preflight on both hosts and guarded retirement are available.
[Manifest directories](../docs/nosctl.md#manifest-directories) support
guarded updates to volumes, VM settings, power, networking and runtime
settings, with explicit recovery after a partial failure. The [controller](../docs/nosctl.md#background-observation)
observes accepted jobs and completes pending distributed transactions.
[Managed VMs](../docs/nosctl.md#managed-vms) opt into power reconciliation.
Crash recovery on a prepared standby requires independent host fencing.
An explicit cold relocation requires stopped acknowledgements from both
hosts instead. The native scheduler filters by CPU and memory over IPC.
Ordinary running VMs can use automatic evacuation during retirement.
The [manifest interface](../docs/nosctl.md#declarative-power-and-runtime-settings)
also handles power for adopted VMs, the runtime node log level, both
firewall scopes, TCP forwarding and [VNet port bindings](../docs/nosctl.md#declarative-vnet-port).
[Join recovery](../docs/nosctl.md#register-endpoints-and-join) confirms
membership from both endpoints and can use the shared operation journal.
An ambiguous external action still needs operator review.

**Lifecycle update, 2027-01-02.** The following stages are implemented
in the native client and the corresponding NOS providers. The
[four-host report](nosctl-hardware.md) covers physical reboots,
replica recovery, throughput and live moves at 75% placement.

| Stage | Available | Boundary |
|---|---|---|
| P0 | [Temporary maintenance and evacuation](../docs/nosctl.md#temporary-maintenance) | Membership and disks stay in place. Resolve managed reservations before evacuation. |
| P1 | [VirtualMachine](../docs/nosctl.md#provisioning-a-vm-from-a-manifest) | Shared NBS images and VNet. Adoption checks identity and the configuration digest. |
| P2 | [Stored intents](../docs/nosctl.md#persistent-resource-reconciliation) | Repair is opt-in and limited to guarded operations. VM power has a separate owner. |
| P3 | [Managed migration](../docs/nosctl.md#moving-a-managed-guest) | Live handover for local restart policies. Resume an interrupted move explicitly. |
| P4 | [Standby selection and preparation](../docs/nosctl.md#fenced-cold-restart) | Select before failure. Crash recovery requires independent persistent fencing. |
| P5 | [Capacity and balancing](../docs/nosctl.md#capacity-and-balancing) | Placement occupancy drives the planner. Continuous balancing is opt-in and scoped to eligible managed guests. |

## What an operator does

With the `lab` context selected, `nosctl nodes` and `nosctl vm list`
cover the cluster. Suppose `a` and `b` run the hypervisor and `c` handles
storage. The registry, VNet and NBS each have three healthy members.
The NBS image `debian12` is already frozen.

```sh
nosctl config use-context lab
nosctl nodes
nosctl node describe a
nosctl vm list
nosctl vm list --node b -o json
nosctl vnet create app --subnet 10.20.0.0/24 --mtu 1400
nosctl vnet firewall create web
nosctl vnet firewall rule add web 'allow in tcp 443'
nosctl vm create web01 --node a --image nbs:debian12 --onto nbs:web01-root \
  --cpus 4 --memory 8GiB --network vnet:app --firewall web --start
nosctl vm describe web01
nosctl vm console web01
nosctl vm migrate web01 --to b --dry-run
nosctl vm migrate web01 --from a --to b --wait
nosctl vm list
```

A complete VM list could look like this. A powered-off VM still has a
folder. A VM name can occur on more than one node.

```text
NODE  NAME    STATE    VCPUS  MEMORY   NETWORK    HOST STATUS
a     build   off          2    4GiB   -          ready
b     build   running      4    8GiB   local      ready
b     web01   running      4    8GiB   vnet:app   ready
```

`nosctl vm stop build` reports both matches and writes nothing.
`nosctl vm stop build --node b` targets one. If `a` times out, list
still prints the two rows from `b`, reports the missing host, and exits
with partial status. It never infers that a machine has disappeared.

## Control plane on each node

Reuse [api.ko](../docs/api.md) on every managed host. It already serves
HTTP/1.1 and WebSocket over mutually authenticated TLS 1.3 on TCP 39234.
The [management bus](../docs/mgmt.md) connects it to registered providers.
The [panel](../panel/README.md) and nosctl can use the same methods.
Keep the existing port, per-host identity, roles, audit log and limits.

```text
Operator workstation
  nosctl  ── HTTPS ──► api.ko on a ─► local mgmt ─► system, net, block, fs, vm, fw
          ├─ HTTPS ──► api.ko on b ─► local mgmt ─► providers loaded on b
          └─ HTTPS ──► api.ko on c ─► local mgmt ─► providers loaded on c

On members of each group
  cluster.ko ───► registry Raft group    membership, addresses, maintenance
  vnet.ko    ───► VNet Raft group        networks, ports, gateways, firewall
  nbs-mds.ko ───► NBS Raft group         storage, replicas, writer generations
  hv.ko on a ◄────── ipcnet ──────► hv.ko on b     migration and handover
```

* **Direct connections first.** A seed supplies membership. The CLI
  contacts each host for local data, and one suitable member for a
  replicated resource. Only the operator holds the client private key.
  A console connects directly to the owning node. VM memory, storage
  traffic and inter-host packets never pass through the client. A cluster
  can be managed without a panel VM or a permanently running CLI.
* **Connectivity trade-off.** Each managed endpoint must be reachable
  from the workstation, e.g. over the management network or a VPN. With
  only one reachable seed the registry is visible, but remote VM inventory
  is incomplete. Consider a gateway later only with end-to-end client
  authorization, bounded forwarding and an audit trail at the destination.
  There is no implicit admin delegation to the seed.
* **Ownership.** The registry owns node membership. Each hypervisor owns
  its VM folders, active VMs, local firewalls and forwards. The network
  and storage groups have independent leaders and member incarnations.
  The client combines observed state. It has no durable placement authority.
  A [one-shot allocator](../docs/nosctl.md#automatic-vm-placement) now
  handles create without `--node`. It filters by compute capacity, then
  probes pairs for disk, image and network fit. Clone stays on its source.
  Keep [vmctl](vmctl.md) separate for durable reservations, reconciliation
  and HA. No automatic failover or cluster-wide name lock.
* **Transport.** Use `GET /v1/host`, `GET /v1/providers` and individual
  descriptors with ETags. Dispatch reads/actions to `POST /v1/call/P/M`
  and jobs to `POST /v1/jobs/P/M`. Stream logs, metrics, jobs and consoles
  via `/v1/stream`. Keep the channel and provider contracts in
  [docs/api.md](../docs/api.md#the-routes). Add typed provider methods
  for missing operations. No arbitrary shell, SSH fallback or arbitrary
  remote file writes through the API.

### Bootstrap and trust

The default listener is `hv0`, usually reachable only from guests.
Add an explicit management API step to the [deployment recipes](../docs/deploy.md)
and document the equivalent console setup for existing machines. Supply
the administrator's public client fingerprint, the management NIC and
source CIDRs. Keep existing panel keys and its `hv0` rules. Do not
open an external listener with an empty allowlist.

```toml
# Example /etc/api/api.toml for a node also serving a local panel
listen = ["hv0", "eth0"]
port = 39234
allow_eth0 = ["192.0.2.0/24"]
```

1. On the workstation run `nosctl keygen operator ~/.config/nos`. On
   each node set the clock, load `api.ko`, install the authorized client
   with `api client add operator admin <client-spki>`, start the service
   and persist startup. Use separate `read` keys for monitoring. Keep a
   console recovery path. Listener or port changes require a restart.
2. Get the server SPKI fingerprint from `api cert` or the trusted
   installation record. A context stores certificate and key **paths**,
   pinned HTTPS endpoints and expected host UUIDs. Verify the pinned
   handshake before sending HTTP. Check the `id`, key, API version,
   caller and role in the `GET /v1/host` response. A changed UUID or
   pin needs explicit re-enrollment. Resolve registry membership
   independently of the generic host name `nos`.
3. Keep the workstation config in `$XDG_CONFIG_HOME/nos/config.toml`
   or `~/.config/nos/config.toml`. Use a private directory, owner-only
   key and config files, locked atomic updates and no secret values in
   `config view`. Precedence is flags, environment, selected context.
   Explicit single-host mode and a cluster context are mutually exclusive.
   Never combine credentials from one context with another's endpoint.

```sh
nosctl config create-context lab --cert ~/.config/nos/operator.crt --key ~/.config/nos/operator.key
nosctl config use-context lab
nosctl config add-host a --endpoint https://192.0.2.11:39234 --pin "$PIN_A" --seed
nosctl config add-host b --endpoint https://192.0.2.12:39234 --pin "$PIN_B"
nosctl cluster init lab --node a
nosctl node join b --via a
nosctl nodes
```

The example assumes ipcnet has already been initialized and started
and `cluster.ko` loaded on both nodes, as in the
[registry setup](../docs/cluster.md#using-it). Treat init as an explicit
bootstrap operation on one verified nonmember. Never initialize a host
because a discovery request timed out.

For an existing cluster, skip init. Bind the context to the registry ID
obtained through a trusted member. `config add-host` learns the API UUID
from that pinned host. It only records a connection. `node join` changes
membership. Removing a local alias leaves the cluster untouched.

### Discovery and identity

Keep four namespaces distinct.

| Object | Identity and checks |
|---|---|
| HTTPS endpoint | API host UUID and SHA-256 SPKI pin, independent of all ipcnet keys |
| Registry member | Registry ID and never-reused node number. Name is a selector. Compare `cluster.status.this_host` with `cluster.hosts`, including both IPC keys during rekey |
| NBS or VNet member | Group ID and member incarnation, checked against the registry host. Resolve the leader separately per group |
| VM | Owner's host UUID plus VM UUID when present. Keep the name as a locator. A runtime ID is local and temporary |

The current [registry provider](../src/crates/modules/cluster/cluster/src/provider.rs)
exposes names, IPC addresses and keys. Its status prints the cluster name.
Add the immutable registry ID, applied revision and invitation IDs to
structured replies. Add a quorum-confirmed inventory read using
[raftmember::read](../src/crates/modules/cluster/raftmember/src/lib.rs).
Bind the result and revision to the same applied view. Expose equivalent
group IDs and authoritative reads for NBS and VNet. Serialize large IDs
as decimal strings under the management wire rules. A label, IP or group
name alone cannot prove identity.

Start with an explicit mapping for each node. Then let an administrator
publish a verified management endpoint, API UUID and SPKI pin for a
specific registry node with a guarded registry update. Add a versioned
log entry and snapshot representation, including restore tests and a
mixed-version gate before writes. Keep local endpoint overrides for NAT.
Require review to replace trusted keys. IPC TCP 39240, the UDP underlay,
public VM addresses and SSH fingerprints are never HTTPS credentials.
A registered node with no mapping still appears as `unconfigured`.

Try configured seeds in order for reads. Verify the registry ID on
every member connection. Mark local or cached membership with source, age and
applied index when there is no quorum. Only confirmed membership can
authorize cluster operations. Remove retired nodes from active routing
and retained connections, including when a name is reused. Keep a
standalone host mode for initial setup and diagnostics.

## A standalone client in every release

Build a host Rust crate with `std` in `tools/nosctl` as a separate Cargo
workspace. Pin its toolchain and lockfile, vendor dependencies and build
with `--locked --offline`. Keep the kernel target, soft-float flags and
build-std configuration local to the kernel. A fresh workstation needs
only the executable and credentials. It can run key generation, TLS,
console, JSON and watch commands without Python, OpenSSL, curl or SSH
programs installed.

| Release asset | Rust targets | Required verification |
|---|---|---|
| `nosctl-linux-x86_64` | `x86_64-unknown-linux-musl` | x86-64 ELF, static, run on Linux x86-64 |
| `nosctl-linux-arm64` | `aarch64-unknown-linux-musl` | AArch64 ELF, static, run on Linux ARM64 |
| `nosctl-macos-universal` | `x86_64-apple-darwin` and `aarch64-apple-darwin` | One Universal 2 Mach-O, test each slice |

For Linux, select [static CRT linkage](https://doc.rust-lang.org/reference/linkage.html)
per target. Reject an ELF with `PT_INTERP` or `DT_NEEDED` using
`readelf -l -d`. Exercise the installed executable in an empty root with
only test inputs. On macOS, [Apple's supported linking model](https://developer.apple.com/library/archive/qa/qa1118/_index.html)
requires dynamic system libraries. Statically link the Rust runtime and
all third-party dependencies, allow only Apple system paths for dynamic
imports, and reject Homebrew, build-machine and unresolved rpaths. Build
both slices with a fixed deployment target, combine with `lipo`, sign the
final executable, verify the signature, inspect each slice with `otool -L`
and run both. Document the minimum OS and signing/notarization status.
Do any distribution signing before generating checksums.

### Port the existing CLI without breaking its users

* Treat the original [single-host protocol fixture](../tests/nosctl_fixture.py)
  as the compatibility baseline. Keep `--host`, `--port`, `--cert`, `--key`, `--pin`, their
  `NOSCTL_*` equivalents, existing verbs and positional forms. Preserve
  `vm create NAME URL [json]` and the existing single-host output and exit
  codes. Make the pin mandatory for connections. The old Python
  verifier skipped comparison when no pin was given. Document that change.
* Split command parsing, contexts, transport, provider discovery, routing,
  jobs, output and resource-specific requests. Use rustls with a pinned
  peer verifier that also verifies the TLS handshake signature. Keep
  ALPN `nos-api/1` or `http/1.1`. Reuse the host-buildable
  [certificate helpers](../src/crates/common/net/web/src/x509.rs) with
  client usage and OS randomness, and the [wire rules](../docs/mgmt.md).
  Accept existing client keys. Refuse key overwrite. Bound headers, body,
  JSON depth and frames, reject duplicate keys and preserve u64 IDs.
* The Python [API test](../tests/api-test.py) imports the script as a
  module. Keep that independent protocol fixture in the test tree after
  porting. Exercise the released binary separately through subprocesses,
  including raw TTY restore on failure and detach with Ctrl-]. Retire
  the Python entry point after parity. Keep the existing source-tree
  command as a developer launcher for the built executable if needed.

### Build and publish

1. On pull requests build and test each target. On the existing `v*`
   trigger in [release.yml](../.github/workflows/release.yml), build
   NOS and the CLI in parallel from the same commit. Embed the tag and
   commit in `nosctl version --client`. Use a macOS runner for the
   Universal binary. Pass outputs through distinct CI artifacts.
2. Keep the current image builder and its [five-file check](../tests/release-images-test.py)
   as an intermediate gate. Extend [stage-release.sh](../scripts/stage-release.sh)
   with a final assembly mode in a fresh directory. Verify the four
   images against their original manifest and the three binaries against
   their build digests. Restore executable mode after artifact download.
   Refuse missing, extra, duplicate or wrong-architecture inputs.
3. Produce one final `SHA256SUMS` over the seven payloads. Validate the
   exact eight-file release set and hashes again after transfer. Keep the
   ISO's internal manifest and the four current image names unchanged.
   Check the installer still selects the system image by name. Add all
   three binary names to the explicit publication list. The release job
   needs every build and verification job. One failed platform blocks
   publication. Only the publisher gets release write permission.
4. Test this assembly with a dry run without publishing. On release,
   verify each downloaded asset against the manifest and check the
   reported tag. Document download, hash verification, `chmod +x` and
   installation as `nosctl` in the release notes and [install guide](../docs/install.md).
   Include one-host and cluster examples. No separate CLI release train.

## Commands, routing and results

A command specifies the resource, method, scope, permitted role and
read/action/job kind. Check those against the target's advertised
descriptor. An absent provider, a method hidden from a reader and an
empty result need different diagnostics when the API can distinguish
them. Missing features never trigger a privileged fallback. Keep
`providers`, `describe`, `call`, `start`, `jobs`, `job`, `wait`, `cancel`
and `stream` for direct use with an explicit target.

| Proposed CLI family | Destination and provider methods already present |
|---|---|
| `nodes`, `node list/describe`, `cluster status` | Registry `cluster.status/hosts`, then per-node `/v1/host`, `system.info`, `system.memory`, `vm.host` where present |
| `node maintenance/address/rekey`, `cluster init`, `node join/remove` | `cluster` actions on a verified member, local rekey on the named host, join job on the candidate. Coordinated workflows below |
| `node cpu/memory/numa/tasks/logs`, `node module list/load/unload`, `node reboot/poweroff` | `system` reads and actions on that machine. Restrict module operations to the provider's loader. Track restart or loss of contact separately from acceptance |
| `node net interfaces/tcp/arp`, `node disks/mounts`, `node api status/clients` | `net`, `block.disks`, `fs.mounts`, `api.status/clients`. Host-local views |
| `vm list/describe/config/console`, `vm disk list/io`, `vm pci list` | `vm.list/get/config_get/config_set/console_read/console_write/disks/disk_io/pci`. Live console via the stream. Config changes use a revision check |
| `vm create/start/stop/restart/clone/delete/migrate`, `vm image import` | `vm` jobs on owner, chosen creation host or migration source. `vm.image` imports a cloud image into NBS |
| `vm disk add/grow/attach/detach`, `vm pci attach/detach`, `vm snapshot` | Owner's `vm.disk_*`, `vm.pci_*` and `vm.snapshot`. Cross-check `vm.devices` and immutable device IDs |
| `firewall list/get/create/delete/policy/rule/assign` | Host-local `fw.list/get/rules/create/delete/policy/add/remove/move/assign`. Require `--node` for local policy |
| `forward list/add/remove` | Owner's `vm.forwards/forward_add/forward_del`. Host TCP port to guest port. Show saved mapping and live listener separately |
| `vnet status/hosts/alerts/list/create/delete/encrypt`, `vnet host add/remove/replace` | One VNet member, `vnet.status/hosts/alerts/networks/network_*/host_*`. Bootstrap with `vnet init` on a selected node |
| `vnet port list/move/delete/firewall`, `vnet public list/add/set/move/remove` | `vnet.ports/port_*/public/public_*`. Public routing at the upstream provider is a separate operator step |
| `vnet firewall list/get/create/delete/policy/rule` | `vnet.firewalls/firewall/rules/firewall_*`. Assign by VNet port. Keep separate from host `fw` even for identical names |
| `nbs init/status/hosts/cs/alerts/encrypt`, `nbs host add/remove/replace` | NBS member, `nbs.init/status/hosts/cs/alerts/set_encrypt/host_*`. Prefer its leader for current health |
| `nbs device list/add/drain` | `nbs.devices`, local `device_add` on the storage host, `device_drain` for the named host and device |
| `nbs volume list/get/create/resize/delete/snapshot/freeze/clone` | `nbs.volumes/volume/volume_*`. Send an attached volume's snapshot to its writer. Report replica health and writer generation |

Use typed flags for day-to-day operations. A slash in the table lists
alternative verbs. For example, on a host-local network use the first
three commands below. The remaining examples act on cluster resources.

```sh
nosctl firewall rule add local-web 'allow in tcp 443' --node a
nosctl forward add local01 --node a --port 8443 --guest-port 443
nosctl forward remove local01 --node a --port 8443
nosctl vnet port firewall 4 web
nosctl vnet public set 203.0.113.9 --port 4
nosctl nbs volume create data01 --size 40GiB
nosctl nbs volume snapshot data01 --name before-upgrade
nosctl nbs volume resize data01 --size 64GiB
nosctl nbs alerts
```

* `--node` chooses an API host. The wire field `vm.create.node` means
  **NUMA node**. Map only `--numa-node` to it. Normalize sizes to bytes
  for VM disks and MiB for VM RAM and NBS. Refuse overflow or rounding.
  Create takes one of URL, a file in the remote host's `/images`, or an
  NBS image. Respect protected VMs, Windows restrictions and provider
  defaults. Accept sensitive user data from files or stdin. A successful
  create followed by a failed start leaves a VM to inspect and start.
* For node settings use `nosctl node config get a`,
  `nosctl node config diff a -f a.toml` and
  `nosctl node config apply a -f a.toml`. Keep the initial schema
  small. Distinguish dynamic changes such as log level from module
  startup settings that take effect on reboot. Return a per-field plan.
  For host configuration add typed, versioned providers for persistent
  interface settings, boot services, labels and API access where missing.
  Reuse [setup's checks](../docs/deploy.md#management-and-private-addresses).
  Show running and persisted state separately. Validate remote network
  changes on the node, stage them with a rollback timer and require
  confirmation over the new endpoint before committing. Keep this out
  of the first release until reboot and loss-of-contact tests pass.
* Add `--context`, `--node`, `--selector`, `--timeout`, `--wait`,
  `--no-wait`, `--dry-run`, `--watch` and `-o table|wide|json` where
  meaningful. Implement selectors against reported properties first.
  Reject unknown flags, repeated keys and unsupported filters. Require
  explicit targets and typed confirmation for destructive writes.
  `--force` has the narrow meaning of a specific provider parameter.

**Implemented.** [NBS device registration](../docs/nosctl.md#register-an-nbs-device)
requires a stable ID, an explicit owner and matching confirmation. The
provider checks group and member IDs on preview and registration.
The guarded calls `device_check` and `device_register` refuse a wipe.
The earlier `device_add` remains available for existing callers.
Use `vm devices` to inspect holders and contents. Device registration
is separate from joining, installing and applying a manifest.

### Inventory and failures

1. Read the registry once per refresh. Fan out over its members with a
   bounded worker pool, initially four hosts, one active handshake per
   host. Reuse sessions per identity. Reserve a separate connection for
   streams. Respect host limits, per-node timeouts and one total deadline.
   Never concatenate a replicated group's list from every member.
2. `nodes` reports name, node number, voter/learner/joining, leader,
   maintenance, API reachability, arch, version, CPU/RAM and available
   services. A node outside the hypervisor role can still be healthy.
   An absent VM provider on a compute host gives unknown VM inventory.
   Only exclude a known non-compute host with explicit evidence.
3. `vm list` reads `vm.list` once per compute host, including off, busy,
   invalid-folder, moving and folderless rows. Extend its row with the
   optional VM UUID currently available via `vm.get`'s configuration.
   Preserve both sides of a move with owner and state. No silent name
   deduplication. Never mutate by a reused local VM number. Resolve a
   bare name only from a complete, unambiguous view, then revalidate
   identity on the owner. An explicit `--node` scopes the operation.
4. Sort by node then resource name and ID. JSON carries `apiVersion`,
   `kind`, `items`, `errors[]` with node, code, field and reason,
   `complete`, `revision` and per-host observation times. Distinguish
   coverage from freshness. This is a set of observations across clocks.
   Report membership changes during a scan and refresh once. Until a
   paged method exists, surface an oversized reply as incomplete.
5. Keep diagnostics and progress on stderr. Exit 0 for complete success,
   1 for a refused or failed command, 2 for invalid usage or no answer
   before submission, 3 for partial results and 4 for an uncertain write.
   A queued job with `--no-wait` returns its handle and accepted status.
   `--watch` uses stream channels where present, and bounded polling
   for resource lists. After a gap or reconnect, relist before diffing.

## Writes and long operations

A write always goes to a verified authority. Support the existing
`read` and `admin` roles, with authorization enforced on the node.
Hide unavailable commands in discovery, still check at execution.
Give every write a request ID visible in the CLI and the server's
audit record. Include caller, target identity, method, result and job
reference. Keep invitation tokens, passwords, user-data, key material
and console input out of logs, command arguments, examples and errors.

* Validate locally, then ask the owning provider for a side-effect-free
  plan where it supports one. `--dry-run` reports blockers, estimated
  changes, required restarts and checks that could not run. It never
  submits the real mutation or reserves resources. Repeat critical
  checks inside the provider when taking the actual holds.
* Extend writes with optional expected identities and revisions. Use
  a stable resource version, independent of volatile metrics. Enforce
  the condition in the same critical section or Raft command as the
  change. Reject stale config edits, reordered firewall rule indices,
  replaced members, devices and VM names. Refuse an operation requiring
  a guard on older hosts that cannot check it. Keep single-host reads
  and supported legacy commands available. Feature-detect additions
  through descriptors and version new Raft commands before rollout.
* Retry reads with a bounded delay, jitter and `Retry-After`. The current
  Python transport retries a send error on a reused connection. The new
  transport must never replay a possibly delivered action or job due
  to a reconnect. Read the resulting state and job record first. Where
  a provider implements deduplication, scope it to caller, operation
  ID, target and normalized arguments. Record it with the authoritative
  change and reject reuse with other arguments. On unsupported methods,
  expired records or insufficient evidence, report `outcome unknown`.
* A job handle includes API host UUID, boot ID and local job number.
  Add a boot ID to the API. Until then keep legacy numeric handles tied
  to their host and current session. A new process must verify the
  identity before a wait or cancel. Follow `notes_since`, report gaps,
  handle expired records and cooperative cancellation. Ctrl-C detaches
  from a submitted job. `nosctl job cancel HANDLE` requests cancellation.
  Never treat disconnect, cancellation or 202 acceptance as completion.
* Respect the [bus limits](../docs/mgmt.md#jobs) of four active jobs,
  32 records, 64 retained notes, 64 KiB parameters and 16 KiB job
  results. Keep regular replies within 256 KiB. Add bounded pages and
  snapshot cursors to growing lists. Protect the 48-method and 32 KiB
  descriptor budgets, and check them at build time.
* Persist multi-step progress locally using a private operation journal
  with target IDs, completed steps and observed revisions.
  `nosctl operation resume ID` rereads the authorities, skips already
  satisfied steps and stops on conflicts. The journal holds no tokens.
  A second workstation must be able to reconstruct the next safe step
  from the servers.
  Durable cluster operations need a server-side operation record and
  a single writer before automatic background execution.

## Cluster lifecycle

### Join an already installed node

`nosctl node join b --via a` orchestrates the current
[invitation protocol](../docs/cluster.md#how-a-host-joins) over two
separately authenticated API sessions. `--via` selects the inviter.

1. Read both host identities and `cluster.status`. Require a healthy
   registered inviter, a confirmed registry view, a configured candidate
   API and an initialized, serving ipcnet identity on `b`. Surface
   missing modules, clock and address problems with setup instructions.
   A stopped member, lost log or existing different cluster blocks join.
   A matching active member returns success after verification.
2. Check the candidate name, IPC key, advertised IP and port, the
   invitation and host capacity, and conflicts. The registry currently
   allows 32 hosts and open invitations combined. Support a reviewed
   IPC address override for NAT. Preview both identities in dry run.
3. Call `cluster.invite` on `a` with `host, ip, port, key`. Deliver its
   single-use token directly in memory to the `cluster.join` job on
   `b`. The invitation lasts 15 minutes by the leader's clock. For a
   manual split flow read a token only from a protected file or stdin.
   Add an invitation ID to the reply and conditional revoke by ID.
4. Verify the committed node number, key, local member and catch-up
   on both sides. Show `joining`, `learner` and `voter` distinctly.
   Learners beyond the five voting slots can be healthy. Enroll the
   verified API endpoint and confirm discovery through another seed.
5. Offer `--with-vnet` and `--with-nbs` as explicit follow-up steps
   using each group's `host_add` job. Verify group and incarnation after
   each. Leave storage device initialization as a separate action.
   Resume a failed group join without repeating registry admission.

If the invite or join reply is lost, inspect membership, pending
invitation and candidate state. Never revoke somebody else's invitation.
If the registry accepted a member but the candidate lost its durable
answer, report a repair case. Follow the [registry limits](../docs/cluster.md#limits)
and removed-key rules. Do not retry init, reuse a retired key, or clear a
Raft log. Keep majority-loss recovery at the operator console.

### Maintenance, drain and removal

```sh
nosctl node maintenance b on
nosctl node drain b --dry-run
nosctl node drain b --to a --wait
nosctl node remove b --dry-run
nosctl node remove b --confirm b
```

Maintenance is temporary. `node maintenance b off` returns the node to
service. Removal permanently retires the registry member and its IPC
keys. `node reboot` and `node poweroff` are separate host operations.
The example can finish only when all groups and data have safe remaining
placements. A three-storage-host cluster may need another host first.

| Step | Required evidence before proceeding |
|---|---|
| Inspect | Pin the node number, keys, API UUID and all group incarnations. Read current voters, caught-up successors, pending changes, quorum and prospective quorum separately in the registry, VNet and NBS. Refuse the last member, an unavailable majority or an unverified target |
| Prevent new work | Set maintenance, then obtain a durable drain generation. Add admission checks to the authoritative VM, VNet and storage paths, including panel and local shell entry points. Until those checks exist, support inspection and explicit migrations only |
| Evacuate compute | List running, stopped, busy, protected and folderless VMs, local files, devices, PCI assignments and active moves. Migrate eligible VMs one at a time per destination. Report blockers. Never delete a stopped VM, discard a disk or drop a forward as cleanup |
| Evacuate network and storage | Verify no bound ports, public gateways, active writers, pending transfers or required replicas remain. Move gateways only after upstream routing changes. Drain devices explicitly and wait for healthy replacement copies, including those shared by snapshots. Require a group-authoritative evacuation report |
| Leave groups | Remove the node from VNet and NBS where it participates, one change at a time through surviving members. Transfer leadership as needed and verify the actual Raft configuration after each change. Keep IPC connected throughout |
| Retire | Revalidate identities, drain generation and group receipts. Commit a guarded `cluster.remove` through a survivor. Verify absence and quorum, drop active routing and report the remaining host cleanup |

The current registry removal request takes a name. Add an expected
node number and key to the committed command. Bind group removal to
member IDs and guard each group's drain against concurrent additions.
Keep a node in maintenance after partial evacuation and expose the last
confirmed step. Cross-group changes are resumable, never atomic.
The [NBS controller](../src/crates/modules/storage/nbs-mds/src/member.rs)
currently passes `maintenance: false` to repair planning. A maintenance
flag or a successful device drain alone cannot establish evacuation.
Reject removal if storage state is unknown, even if a module is absent.

A removed node may miss its removal. Registry removal does not revoke
separate API client keys, power it down or erase its state. Report
outstanding access cleanup. An unreachable machine requires separately
verified fencing and an operator recovery procedure. No generic
`--force` bypass for quorum, fencing or data safety.

## VM migration

```sh
nosctl vm migrate web01 --from a --to b --no-wait
nosctl job get HANDLE
nosctl job wait HANDLE
nosctl vm migrate web01 --from b --to a --cold --dry-run
```

* Add a typed `vm.migrate_check` read reusing the source planner and a
  non-reserving destination check. Return all blockers by resource.
  The source confirms the VM is running from a folder, has at least one
  writable NBS volume and no writable local disk. Check read-only files,
  folder limits, assigned hardware, TCP forwards, host-local network,
  fixed local port and host public mappings. Require a compatible VNet
  port when networked. Check destination name, room, incoming migration
  slot, CPU extension and model digest, TSC tolerance and service health.
* Submit the existing `vm.migrate` job on the source with `name`, target
  registry `host` and `cold`. Live is the default. Cold pauses before the
  copy. It has the same storage and compatibility requirements. Report
  phase, bytes, rounds, pause and transferred flows. Use the existing
  [handover](../docs/hypervisor.md#moving-a-vm-to-another-host) over
  ipcnet. Only the NBS writer-generation change decides ownership.
* Before handover the provider can honor cancellation. After handover
  begins show the decision as pending until confirmed. On a lost reply,
  inspect both hosts, the deciding volume's writer and the port generation.
  Expose missing evidence as new reads. Never start a second copy, reverse
  the move, or steal the volume on timeout. Confirm the destination runs
  the same UUID, the source relinquished it and the folder and network
  agree. Surface incomplete cleanup independently from VM availability.

## Resource reconciliation

The [implementation plan](reconciliation.md) breaks this down by provider,
state machine, wire version, installation evidence, retry and failure test.
Use [R0–R4](reconciliation.md#first-slice-on-vnet) for the first VNet,
[the next resources](reconciliation.md#expanding-the-resource-set) for
N3–N7 and [continuous VM management](reconciliation.md#continuous-vm-management)
for the optional controller.

**Decision.** For declarative management, start with observation,
`diff` and one-shot `apply`.
Keep continuous reconciliation inside the service responsible for the
resource. Add a VM controller when operators need a VM kept running or
automatically placed while no workstation is connected. A new generic
control-plane daemon and another copy of all NOS state would give two
writers authority over the same resources.

A reconciler repeatedly reads desired state, observes actual state and
chooses the next safe change. After each change, failure or restart it
reads again. Success means the desired condition is observable. A
successful request alone only says the provider accepted or performed
a step. This is the [controller pattern](https://kubernetes.io/docs/concepts/architecture/controller/)
applied to NOS.

| Need | Mechanism | Example |
|---|---|---|
| See drift | `get`, `list`, `diff`, `--watch` | A running VM has a saved forward whose listener failed to start |
| Repair once | `apply` from the workstation | A network was created before the connection broke. Read its settings and perform only the missing changes |
| Keep a condition true | An elected controller or local agent with durable intent | Restore replication after a device fails, or reinstall a committed port rule on a rebooted host |
| Execute an event once | Explicit action or tracked job | Reboot, snapshot, migrate, rotate a key or invite a node. Never repeat these merely because a manifest is present |

### Existing owners and boundaries

* [Raft membership](../src/crates/modules/cluster/raftmember/src/lib.rs)
  already compares the application's wanted voters and learners with
  the actual configuration in `keep_membership`. Show pending promotion.
  Repeatedly issuing `host_add` would race it.
* [NBS repair](../docs/nbs.md#repair) already observes chunk servers,
  plans joins and replaces lost or drained replicas. Report the reason
  for degradation, progress and remaining risk through nosctl.
* The [VNet keeper](../src/crates/modules/hypervisor/hv/src/vnet.rs)
  refreshes the hypervisor's switch and firewall from the committed
  table. Expose both the committed generation and the last installed
  generation per host. A partition can leave one switch behind.
* The host owns files and running processes. A VM's saved configuration
  and live configuration may intentionally differ until restart. A
  stopped VM stays stopped unless the operator has explicitly opted it
  into a run policy. Preserve manual stop, maintenance and migration
  holds. The existing guest reset option does not establish HA.

### First declarative slice

Use the same planning path for a typed command and the corresponding
manifest. A provider reads one resource and produces the next action
from its spec, actual state and revision. The CLI previews or submits
that action. Keep the planner free of I/O so that tests can run it on
partial state, conflicts and retries. Commit through existing services.

```text
read spec and current state
        │
        ├── unavailable or ambiguous ─► Unknown, keep the current owner
        ├── conflicting generation ───► Conflict, refresh and replan
        ├── equal ────────────────────► zero writes, check installed state
        └── change needed ────────────► validate and commit one guarded step
                                              │
                                        read back and verify
```

Return `generation`, `observedGeneration`, `conditions`, `reason` and the
last transition time. A status update never changes spec generation.
For a VNet, a committed change advances the desired generation. Each
affected switch reports the generation it installed. Set `Ready` only
when every required observation confirms that generation. Re-read on
completion or timeout. Use notifications to wake the observer and a
bounded periodic refresh to recover from missed notifications.

Start with network creation and enabling encryption. A manifest is a
versioned, typed request. The operator owns the file. The provider owns
the accepted configuration. A separate `nosctl controller run` process
can verify accepted changes and record completion in RDB.

```toml
apiVersion = "nos/v1alpha1"
kind = "VNet"

[metadata]
name = "app"

[spec]
subnet = "10.20.0.0/24"
mtu = 1400
encrypt = true
```

```sh
nosctl diff -f app.toml
nosctl apply -f app.toml --dry-run
nosctl apply -f app.toml --wait
nosctl status vnet app -o wide
nosctl wait vnet app --for ready --timeout 90s
nosctl diff -f app.toml
```

1. Parse strictly, normalize defaults and units, identify the context
   and group, read the current revision and compare only explicitly
   managed fields. Print a deterministic plan with create, update,
   unchanged, blocked and requires-replacement outcomes. Reject unknown
   fields. Never interpret a failed read as absence.
2. Missing network means create. Same subnet and MTU with encryption
   off means one guarded enable. A different subnet or immutable field
   means stop and explain the required replacement. Never delete and
   recreate automatically. Before changing an existing unmanaged
   resource require `--adopt` and record the managed field set and
   resource ID with the provider. Never overwrite another owner's
   fields without a reviewed transfer. A second identical apply must
   write nothing. Removing a manifest never deletes live state.
3. Enforce expected identity and revision at commit. A stale write
   returns conflict and a fresh diff. On a lost response read the
   resource again. Distinguish committed, propagated, failed and unknown.
   `--wait` checks the affected hypervisors and reports any missing
   observations. An offline host cannot be counted as synchronized.
4. Extend to owned firewall rule sets with stable IDs and atomic ordered
   replacement, forwards keyed by VM UUID and TCP port, NBS volume
   creation and grow-only changes, then VM configuration. An explicit
   policy must authorize disruption. Keep disk wipe, volume deletion,
   shrink, key rotation, force attach, membership and migration outside
   unattended apply. No implicit prune.

### When a continuous VM controller is worth adding

If the operator asks for `running` across crashes, automatic maintenance
evacuation or persistent placement guarantees, implement the
[vmctl plan](vmctl.md) against the existing migration protocol. Introduce
a durable VM UUID, spec generation, desired power state, placement policy
and single current owner with a fencing generation. Store intent and
reservations in vmctl's replicated state. hv agents report observed
generation, actual power state, owner, conditions and last error. Keep
unmanaged host folders out until explicit adoption.

Only the elected controller plans. Re-evaluate on events and a bounded
periodic scan. Serialize work per UUID, cap retries with backoff, expose
permanent blockers and resume from observed effects after a leader
change. Route panel, local shell and CLI changes to managed fields through
that same owner. A manual stop must update intent before the controller
can undo it.

**Failure case.** If the API of node `a` stops answering, its VM can
still be serving requests. Report `Unknown`. Before starting it on
`b`, require a quorum decision, proven expiry or revocation of the
previous execution lease and fencing of the old owner, plus NBS writer
and VNet port generation checks. A disk fence alone cannot stop a VM
executing or replying on the network. Until the partition, clock,
pause and reboot tests prove one active owner, automatic restart on
another host stays disabled.

## Delivery order and acceptance

Each step is independently reviewable. The first usable release combines
N0–N2. Expose later verbs as their server-side checks arrive.

| Step | Work | Evidence required to ship |
|---|---|---|
| N0 | Rust binary, existing commands, packaging and release workflow | CLI parity, all three assets run, linkage verified, wrong pin refused, dry release rejects missing or corrupt artifacts |
| N1 | Per-node HTTPS bootstrap, contexts, explicit endpoint inventory, registry IDs, strong membership reads | Two pinned seeds, same-name foreign cluster refused, lost seed handled, wrong roles and mixed API versions tested |
| N2 | `nodes`, cluster `vm list`, named VM commands, guarded VM writes, create, jobs and console | Three nodes, duplicate names, stopped VMs, unreachable member and reader account. An ambiguous command produces zero writes |
| N3 | Guarded cluster init/join, invitations, maintenance, node inspection and configuration diff/apply | Lost reply before and after commit, revoked or expired invite, stopped member and resumed join without a second membership change |
| N4 | VNet, both firewalls, TCP forwards, NBS volumes and devices, group membership | Verify effective rules and traffic, port conflicts, writer-side snapshots, stable device ID and expected storage group. Never initialize storage in join |
| N5 | Live and cold moves, typed preflight and operation recovery | Confirm UUID, writer and network after success, rejection, cancellation, lost reply and source/destination reboot |
| N6 | Drain and retirement with admission holds, group receipts and guarded removal | Four nodes with capacity for three replicas after removal. Inject a failure between every pair of steps. Prove last-voter and unsafe evacuation refusals |
| N7 | Extend diff/apply to resource manifests, propagation and drift reporting | Reapplying makes zero writes, concurrent edit conflicts, missing input preserves resources, partition gives pending status |
| N8 | Optional endpoint publication, managed VM placement and HA as separate proposals | Upgrade and snapshot compatibility for registry changes. VM controller requires a demonstrated need and a single-owner proof under partitions |

### Implementation checklist

Deliver each item as a reviewable change. Keep host tooling independent
of kernel builds. A feature that needs new server behavior ships only
once a new CLI can identify a server that supports it.

**N0. Client and release pipeline**

- [x] Capture the existing single-host requests and outputs as fixtures.
  Separate the Python test client from the executable entry point.
  Keep a [parity matrix](../docs/testing.md#native-nosctl) for flags,
  environment, commands, console and failure exits.
- [x] Create the host workspace. Implement local version, key generation,
  fingerprinting, config validation, then the pinned HTTP client. Test
  bad pins with a server that counts application requests.
- [x] Add provider lookup, typed errors, job following, WebSocket streams
  and terminal cleanup. Test against the panel mock and real api.ko.
- [x] Add the two musl targets and the two macOS slices. Exercise
  [final release assembly](#build-and-publish) with the actual staged
  files and a deliberately incomplete matrix. Check that the installer
  still selects its own image by name.

**N1–N2. Inventory and the first operating release**

- [x] Make management access reproducible on a newly installed node.
  Add explicit context creation, host pin enrollment and seed failover.
  Document how to migrate from the single-host environment variables.
- [x] In [system.info](../src/crates/kernel/src/system.rs)
  expose a boot identity stable across API module reloads. Add confirmed
  registry identity and member reads. Include a stable VM UUID in
  [inventory replies](../src/crates/modules/hypervisor/hv/src/provider.rs)
  where known. Distinguish an unknown UUID from an absent VM.
- [x] Implement bounded parallel reads, deterministic sorting and JSON
  output, partial-result exit status and scope-aware name resolution.
  Black-box test three hosts, including duplicate VM names, two seeds,
  a detached VM console and a node with no hypervisor.
- [x] Add version and identity guards to owner-side VM lifecycle writes. Port VM
  lifecycle, image source selection and storage options. Verify a
  duplicate create cannot modify a pre-existing folder. Recheck the
  chosen node and VM identity before start, stop and delete.
- [ ] Rehearse a tag with an existing three-node cluster. Install each
  downloaded CLI and run inventory, create on a selected node, start,
  inspect, stop and explicit cleanup. Record the supported API versions.

**N3–N6. Membership and operations**

- [x] Add invitation IDs and conditional revoke, [node join](#join-an-already-installed-node)
  and the first typed node setting with a read-only diff.
- [x] Recover a partially admitted member after a lost response and
  persist enough progress to resume a multi-step operation. A lost
  invitation before token delivery or missing local Raft log requires
  manual inspection. Never repeat credential delivery.
- [ ] Implement host and group selectors separately. Add read commands
  for both firewall scopes, forwards, ports, gateways, chunk servers,
  volumes and devices before enabling their mutations. Check group
  identity and member incarnation when registering a device.
- [ ] Reuse the [migration planner](../src/crates/modules/hypervisor/hv/src/migrate.rs)
  for preflight, then expose source submission, wait, cancellation and
  resolution after handover. Test cold and live moves using a guest
  whose counter, disk writes and network traffic can be verified.
- [x] Introduce persistent drain holds and group evacuation evidence
  before enabling [node removal](#maintenance-drain-and-removal).
  Test idle retirement on three NOS hosts and second-operator recovery
  from lost replies at the VM, VNet, RDB and registry steps.
- [ ] Exercise loaded retirement on four storage hosts. Interrupt
  live migration and replica rebuild, transfer leadership during
  evacuation and confirm data, guest ownership and networking.

**N7–N8. Declarative management and optional automation**

- [x] Start the [VNet comparison](reconciliation.md#first-slice-on-vnet)
  once N4 reads exist. Release resource writes only with guarded commits,
  installation evidence and idempotent retry tests. Add a resource kind
  at a time. Reuse the earlier node configuration and drain checks.
- [x] Keep endpoint publication independent from power reconciliation.
  Existing contexts and unmanaged VM folders continue to work without
  the controller. Require the [external fence](../docs/nosctl.md#fenced-cold-restart)
  for automatic cross-host restarts.
- [ ] Exercise the external interlock with a real power controller and
  the failure cases in the [fencing gate](reconciliation.md#r9-gate-automatic-failover-on-fencing)
  before deploying unattended recovery.

### Test plan

* Unit-test CLI parsing, contexts, target resolution, output and errors
  against fixtures from the real descriptors. Use the [panel mock](../panel/README.md)
  for multi-host failures. Include slow nodes, 429, revoked credentials,
  pin mismatch, truncated streams, job reuse after reboot, missing modules,
  conflicting names and lost replies. Record the actual mutation count.
* Add a subprocess suite for the distributed CLI against three NOS hosts
  using [the test hub](../tests/hub.py). Follow the existing
  [API](../tests/api-test.py), [cluster](../tests/cluster-test.py),
  [VNet](../tests/vnet-test.py), [NBS](../tests/nbs-test.py),
  [VM storage](../tests/hv-nbs-test.py) and [migration](../tests/vm-migration-test.py)
  gates. Use distinct management and IPC addresses. Exercise both
  architectures for host operations and x86-64 for VMs. Test bootstrap
  and upgrade via the [deployment gate](../tests/deploy-test.py).
* Run `make check`, both kernel builds and smoke boots for server
  changes. Follow the [area gates](../docs/testing.md) for affected
  providers, TLS, the management wire, consensus and storage. Cover
  malformed descriptors, stale preconditions and migration failures
  with [web tests](../tests/web-test.py), [network fuzzing](../tests/net-fuzz.py),
  [Raft tests](../tests/raft-test.py), [NBS fuzzing](../tests/nbs-fuzz.py)
  and [hypervisor fuzzing](../tests/hv-fuzz.py).
* A tag rehearsal must install the exact packaged client on Linux and
  macOS, connect to the matching NOS image, run `nodes` and `vm list`,
  and exercise the current and previous supported API contracts. Keep
  server changes additive for older clients and the panel. Verify the
  downloaded image set with the existing installer and update tests.
