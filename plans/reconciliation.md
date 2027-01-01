# Resource reconciliation in NOS

**Implementation plan, 2026-12-30.** This is the detailed work behind
[the nosctl milestones](nosctl.md#delivery-order-and-acceptance), especially
N3, N4, N6 and N7. The interfaces below are proposals. The first end-to-end
test should work on one VNet across three nodes before we generalize.

**Implementation status, 2027-01-01.** The [RDB branch](rdb.md) connects
the CLI and panel to a common operation journal, guarded VM creation
claims and accepted VNet manifests. The [operator guide](../docs/nosctl.md)
covers the executable subset. An optional controller follows RDB changes
and records verified outcomes under a lease. Explicitly adopted VMs have
[managed power and optional external fencing](vmctl.md#implemented-ownership-protocol).
The planner accepts one NBSVolume, VNet, VNetPort, VNetFirewall, HostFirewall, TCPForward,
VMSettings, VirtualMachine, ManagedVM or NodeSettings per document.
[Manifest directories](../docs/nosctl.md#manifest-directories) group
up to 32 documents with dependency checks and per-file recovery.
[VNetPort](../docs/nosctl.md#declarative-vnet-port) can change a port's
firewall and attach a free address in one VNet table revision. It checks
the VM UUID, port generation, current gateway and drain holds. Moving
a port or gateway and detaching an address remain explicit operations.
[TCPForward](../docs/nosctl.md#declarative-tcp-forwarding) binds a host
and VM identity to a saved mapping and reports the listener separately. [HostFirewall](../docs/nosctl.md#declarative-host-firewall)
uses the API host ID and file SHA-256 and checks installation separately. [VNetFirewall](../docs/nosctl.md#declarative-cluster-firewall)
replaces an existing policy using a replicated identity and revision check.
ManagedVM controls desired power with a UUID pin. NodeSettings covers
runtime log level with a boot ID and old-value check. Scope below
includes future work.

**Update, 2027-01-02.** [Registered intents](../docs/nosctl.md#persistent-resource-reconciliation)
use conditional revisions in the control database. Registration defaults
to observation. The elected external controller with `--reconcile` can
repair explicitly enforced runtime log levels, firewall rules, forwarding,
port bindings and volume growth. Provider identity and revision checks
remain mandatory after the lease check. Guest creation, deletion and
replacement require an explicit operator action. Power reconciliation
uses the managed VM record. [Balancing](../docs/nosctl.md#capacity-and-balancing)
has a separate opt-in and uses the managed migration protocol.

## What to build first

A command can succeed before all hosts use the change. Suppose the
operator wants encryption enabled on `app`. The VNet leader commits the
change, two hypervisors install it and a third is offline. The correct
answer is **committed, two of three confirmed**. Reissuing the write
does nothing useful. When the third host comes back, its existing keeper
installs the current table. The next observation can report `Ready`.

Give the operator three tools.

* `nosctl diff` answers what would change and what still has to converge.
* `nosctl apply` performs a finite set of guarded changes. It exits after
  submitting and verifying them, or after a deadline with a precise report.
  Closing the laptop leaves the accepted configuration on NOS.
* `nosctl status` and `nosctl wait` observe that same configuration later.
  Providers and their local agents continue the work.

A manifest on a laptop can only affect the cluster when submitted. If
someone later edits the live configuration, the next diff reports it.
Keep continuous enforcement of externally authored files out of the first
release. Never make a client poll in the background to keep a VM alive.

## Authority and ownership

| Resource | Durable state today | Who does the work | First supported change |
|---|---|---|---|
| Node settings | Each node's configuration and startup files | Typed host providers | Inspect and validate, then apply one setting with rollback |
| Cluster hosts | Registry Raft group | `cluster.ko`, ipcnet and raftmember | Observe convergence after explicit join or removal |
| Network, port, public IP, cluster firewall | VNet Raft group | `vnet.ko` and each host's hv keeper | Create a network and enable encryption |
| Host firewall and TCP forward | Host policy files and the VM's saved configuration | Local hv switch and forwarding service | Compare a saved rule or mapping with its active state |
| Volumes, membership and replicas | NBS metadata Raft group | NBS leader, chunk servers and writer | Create and grow volumes, observe existing repair |
| VM configuration | Owner's VM folder and UUID | The owning hypervisor | Edit a stopped VM, show pending changes on a running VM |
| Desired VM power and placement | RDB control | Leased native or external controller and hv agents | Adoption required. A planned move needs both hosts stopped. Crash recovery requires independent power fencing |

The registry, VNet and NBS remain separate authorities. There is no
transaction across their logs. Reuse the existing
[Raft membership loop](../src/crates/modules/cluster/raftmember/src/lib.rs),
[NBS repair](../docs/nbs.md#repair) and
[VNet keeper](../src/crates/modules/hypervisor/hv/src/vnet.rs).
A remote API timeout says nothing definitive about a host's execution,
its vote, its replicas or the VM it was last seen running.

### Three different forms of state

1. **Requested** is a typed manifest or an equivalent CLI command.
   Only the fields explicitly requested are candidates for change.
2. **Committed** is the configuration the authoritative service has
   accepted. The controller reads it after a reboot or leader change.
3. **Observed** is what the running component actually installed, with
   its host, boot identity and last successful observation. An unavailable
   observer contributes an unknown result. It cannot prove absence.

Compare requested against committed to plan a write. Compare committed
against observed to decide readiness. A resource can have an empty diff
and still be unhealthy. Keep these results separate in every output.

## First slice on VNet

### R0. Agree on identity, fields and compatibility

- [ ] Define a versioned `VNet` schema. Support one TOML object per file
  initially. Reject unknown keys, duplicate keys, malformed addresses,
  floats where integers are expected, invalid names and oversize inputs
  before any writes. Use the same validators as
  [vnetmeta](../src/crates/common/net/vnetmeta/src/lib.rs).
- [ ] Scope a network by registry ID, VNet group ID and VNI. Names
  locate resources. VNIs are never reused within a group. A delete
  followed by a create with the old name requires a new review.
- [ ] Expose the group ID and a confirmed view on the management bus.
  Use `raftmember::read` and wait for a view at least as new as the
  confirmed index. Return the actual view's applied index. A follower's
  last local view can still be displayed with its source and freshness.
  It cannot authorize creation by reporting an object missing.
- [ ] Define the following version fields. Treat each as scoped to its
  authority and encode large numbers as [mgmtwire](../docs/mgmt.md)
  requires. Never compare wall clocks to order operations.

| Field | Source and invariant |
|---|---|
| `resourceVersion` | Last accepted change to this object's configuration or ownership. Used for conditional updates |
| `generation` | Last spec change. Ownership-only updates leave it alone. Use the applying Raft index for new changes |
| `tableRevision` | Existing VNet table revision. Also changes for unrelated ports, firewall rules and public addresses |
| `observedGeneration` | Spec generation fully installed by one agent. Never advance on a partial installation |
| `bootId`, `instance`, `hostsDigest` | Freshness of a local observation. The VNet module instance and registry address digest are local cache inputs. They cannot substitute for group identity or object version |

For existing objects restore a deterministic baseline version from the
old snapshot's table revision and VNI, scoped to the group. Use a
distinct legacy version namespace so that a future Raft index cannot
alias that value. Keep a version for the network collection to guard
creation when a name is absent. A conservative first implementation can
use the table revision for that check and return a conflict on unrelated
table changes.

### R1. Implement a deterministic planner

- [ ] Put the resource-specific comparison in the kernel-independent
  VNet metadata crate. Link the same implementation into the Rust CLI
  and VNet module. Keep file parsing, TLS, time and allocation-dependent
  service calls outside the comparison. The server repeats validation.
- [ ] Use a small typed domain for `Absent`, `Present` and `Unknown`.
  Preserve desired-field presence. For an existing network, leaving
  `mtu` out preserves its configured MTU. For a new one, resolve the
  NOS defaults once and show them before applying.
- [ ] Plan exactly one operation per object in this first slice. Check
  conflicts and immutable fields before proposing any mutable change.
  Ignore address allocation cursors, counters, uptime and status fields.
- [ ] Limit the first managed fields to `subnet`, `mtu`, `out` and
  `encrypt`. Create with encryption enabled. Support enabling it on an
  existing network. Route requests to disable it through a separately
  reviewed imperative change. Never implement replacement as delete plus
  create.

```toml
apiVersion = "nos/v1alpha1"
kind = "VNet"

[metadata]
name = "app"
manager = "platform"

[spec]
subnet = "10.20.0.0/24"
mtu = 1400
out = true
encrypt = true
```

| Confirmed state | Planned operation | Writes |
|---|---|---|
| Missing, valid and disjoint subnet | Create with compare-on-absence | One |
| Identical managed spec, all switches current | Unchanged, ready | Zero |
| Identical managed spec, switch behind | Unchanged, wait for the keeper | Zero |
| Same VNI, owned fields, only encryption missing | Enable encryption conditionally | One |
| Different subnet, MTU or outbound policy | Requires replacement, show dependents | Zero |
| Same name, unexpected VNI or conflicting owner | Conflict, show both identities | Zero |
| Matching unmanaged object | Report unmanaged. Change ownership only on explicit adoption | Zero by default |
| Missing quorum, incomplete inventory or stale authority | Unknown or blocked, explain the failed check | Zero |

Default `manager` to `nosctl`. In the first version a single manager
owns one explicit field set per resource. Keep that set and a copy of
the last accepted managed values, bounded by the schema. The manager
name records intent. Authorization still comes from the authenticated
API role. Never allow a manager name supplied by a caller to grant access.

Compare the last accepted values, current values and new request. An
external edit to an owned field becomes a conflict if applying would
overwrite it. Show the previous value, the current value and the
requested value. A reviewed adoption or ownership transfer binds the
current ID and version. Preserve fields omitted from an update.
Releasing ownership is explicit and leaves the resource present.
Keep imperative changes available to administrators and version them
through the same state machine so they are visible on the next diff.

### R2. Add guarded provider methods

Use the existing [host API](../docs/api.md#the-routes) and management
bus. At the planning baseline the VNet descriptor uses 31,408 bytes of
the 32 KiB limit. Register a separate `vnet_config` provider from the
**same** VNet module, sharing its state and lifetime. Keep the existing
`vnet` provider compatible. Reserve a small `hv_status` provider for local
installation reports. Count provider slots and check both descriptors
against the limits before adding more methods.

| Proposed method | Kind | Contract |
|---|---|---|
| `vnet_config.get` | read | One confirmed object or confirmed absence, group and collection versions, current ownership, affected node IDs |
| `vnet_config.plan` | read | Validate normalized desired fields, return before/after, operation, guards and blockers. No reservations, jobs or log mutations |
| `vnet_config.apply` | action | Revalidate identities, fields and guards. Submit one bounded metadata command. Return VNI, generation, version and table revision |
| `hv_status.network` | read | Local boot ID, group ID, VNI, received revision, installed generation, effective settings and outstanding errors |

A versioned plan is an input to verification. Never trust a client-supplied
diff or a `ready` flag. Keep the existing `read` and `admin` separation.
Declare every method and parameter in the descriptor and test it through
`GET /v1/providers`. Reject unsupported versions before a mutation.

Example update request to `POST /v1/call/vnet_config/apply` after the
operator reviewed the plan. IDs here illustrate the proposed wire format.

```json
{
  "schema": 1,
  "registry_id": "00000000000000000000000000000001",
  "group_id": "00000000000000000000000000000002",
  "name": "app",
  "manager": "platform",
  "expect_vni": 7,
  "expect_version": "raft-41",
  "encrypt": true
}
```

For create, require `expect_absent = true` and the observed collection
version instead of a VNI. Reject both guards together and reject neither.
An update requires the same VNI and resource version even after a new
leader takes over. Add explicit adoption to the same guarded command so
that a conflict leaves ownership and spec unchanged.

- [ ] Extend [command.rs](../src/crates/common/net/vnetmeta/src/command.rs),
  [apply.rs](../src/crates/common/net/vnetmeta/src/apply.rs) and
  [snapshot.rs](../src/crates/common/net/vnetmeta/src/snapshot.rs).
  Preserve decoding of historical operations. Add a versioned command
  and snapshot form, with checks on counts, values and ID relationships.
  Keep restores of VNM1 and VNM2 test fixtures.
- [ ] Reuse the existing network and encryption validation. Enforce
  group ID, VNI, expected version and owner in the replicated apply path.
  Keep create, field changes and ownership in one entry. Increment the
  table revision only for a change that affects a switch. Make legacy
  `NetworkCreate`, `NetworkEncrypt` and delete paths update or retire
  the object's metadata too. Never consult a clock or another service
  from replicated apply.
- [ ] [ops.rs](../src/crates/modules/net/vnet/src/ops.rs) already checks
  subnets against registry addresses outside VNet. Check the registry
  again before submit and verify it after commit. If a simultaneous
  address change creates an overlap, report a blocking conflict and
  prevent dependent starts. Do not promise atomicity across groups.
- [ ] Use the existing [Raft request session](../docs/raft.md#a-members-own-asks)
  for retries of the same in-flight proposal. After a lost HTTPS reply
  look up the object and guards again. A new HTTP call starts another
  session. Require evidence before attributing an observed result to
  the original request. Preserve `Unknown` when attribution matters
  and cannot be established.
- [ ] Install readers first. Activate new writes and snapshot emission
  only after every voting and learning member supports them. Enforce
  that floor on later joins, restores and replacement members. Keep
  identical canonical snapshot and digest bytes before activation.
  Initialize metadata for all existing networks in one replicated
  activation step. Replay across the boundary must produce the same
  versions as restore followed by replay. After activation an old
  writer cannot rejoin. Document the minimum
  rollback version and rehearse a mixed-version upgrade.

### R3. Make local installation observable and retryable

The current [table method](../src/crates/modules/net/vnet/src/provider.rs)
can answer `same` for the tuple of module instance, table revision and
registry hosts digest. The [keeper](../src/crates/modules/hypervisor/hv/src/vnet.rs)
remembers that tuple at the end of a turn. In that path
[cluster_networks](../src/crates/modules/hypervisor/hv/src/net.rs) can
return false, [set_table](../src/crates/modules/hypervisor/hv/src/tunnel.rs)
can return early on allocation failure and
[refresh_cluster](../src/crates/modules/hypervisor/hv/src/firewalls.rs)
reports per-policy errors. A remembered download alone cannot certify
that the switch installed everything.

- [ ] Carry the group ID, VNI and network generation through the table
  and its decoder. Define capability negotiation during rollout. An
  older keeper may continue serving its compatible configuration.
  Show its installation evidence as unavailable.
- [ ] Separate the fetched tuple from successfully installed state.
  Prepare allocations outside locks. Propagate errors from subnet,
  tunnel, firewall, public mapping and port steps. Track failures by
  affected resource. A failed shared step affects every dependent
  network. Update installed evidence only after required steps succeed.
- [ ] Keep local retry work pending on failure. Retain the desired data
  for another attempt or request the full table again even when its
  revision is unchanged. Coalesce newer updates and discard stale
  completions. Preserve revocation of moved ports during partial failure.
  If a newly required protection cannot be installed, block affected
  traffic until it can be enforced. Test that transition explicitly.
- [ ] Observe a fresh agent instance after hv reload or host reboot.
  Invalidate old evidence after VNet group replacement. A refreshed
  hosts digest also invalidates affected routes. Reset readiness on
  missing input or expired observations. Keep errors and the last
  successful configuration separately visible.
- [ ] Publish bounded read-only snapshots over `hv_status.network`.
  Unregister providers before disposing of their state. Test an
  in-flight status read during module unload, failed registration
  after the first provider succeeds, and reload with an unchanged table.

**Who has to confirm.** Derive required nodes from the confirmed VNet
port bindings, gateway assignments and any hosts responsible for this
network's forwarding. Resolve host IDs through a confirmed registry
view. Include both owners during handover. Never infer the required set
from the subset reachable over HTTPS. Validate that the set and object
are still current after collecting observations. If the set changes,
rescan within the original deadline. A newly created network without
consumers is `Committed` with propagation `NotApplicable`. Validate the
generation on the first attachment. New managed starts must wait for
required local settings before exposing the port.

### R4. Expose one-shot reconciliation in the released CLI

```sh
nosctl diff -f app.toml
nosctl apply -f app.toml --dry-run -o json
nosctl apply -f app.toml --wait --timeout 90s
nosctl status vnet app -o wide
nosctl wait vnet app --for ready --timeout 90s
nosctl diff -f app.toml --exit-code
```

- [ ] Run through the normal context, certificate, registry and
  [provider routing](nosctl.md#commands-routing-and-results). A reader
  can diff, dry-run, inspect and wait. Applying requires an admin.
  A preview can only call read methods. Cap all requests and responses
  at the [bus limits](../docs/mgmt.md#jobs) and validate the response
  schema before trusting any field.
- [ ] Share the plan between `diff`, `apply --dry-run` and `apply`.
  The applying invocation takes a fresh plan. For unattended review
  allow an expected object version and ID from a previous diff.
  Never silently accept a changed target. Recheck all dependencies.
- [ ] Write the operation ID, context, stable IDs, guards and step
  before sending a change. Save the returned generation as soon as
  it arrives. Exclude credentials and raw payloads. Reload the record
  after interruption and re-read the authority. Never replay a
  non-idempotent job after a broken connection.
- [ ] `--no-wait` returns the committed identity and generation or an
  accepted job handle. `--wait` follows exactly that generation.
  A superseding change ends the wait with `Superseded`. An explicit
  `wait` without a generation pins the one read at entry. Do not follow
  a newly created resource with the same name.
- [ ] Keep the existing cluster [exit codes](nosctl.md#inventory-and-failures).
  Reserve 5 for a confirmed actionable diff with `--exit-code`. By
  default a successful diff returns 0. A known conflict or timeout with
  complete evidence returns 1, missing observations return 3 and a write
  of unknown outcome returns 4. Never turn 4 into a second submission.
  Preserve the distinct exit 2 for invalid usage or no answer before
  submission. Report the failing stage for automation.

Example status after one host goes offline. Generation 42 was accepted.
A repeated apply submits zero changes even while the last agent is down.

```json
{
  "apiVersion": "nos/v1alpha1",
  "kind": "VNet",
  "metadata": {"name": "app", "vni": 7, "resourceVersion": "raft-42", "generation": 42},
  "status": {
    "diff": "Unchanged",
    "committed": true,
    "ready": "Unknown",
    "reason": "MissingObservation",
    "required": 3,
    "confirmed": 2,
    "nodes": [
      {"node": "a", "observedGeneration": 42, "installed": true},
      {"node": "b", "observedGeneration": 42, "installed": true},
      {"node": "c", "observedGeneration": null, "installed": null, "reason": "Timeout"}
    ]
  }
}
```

Keep progress outside JSON stdout. Include group and node IDs, sample
time, conditions and last transition time in the full response. Use
`True`, `False` and `Unknown` for readiness. Return the first actionable
error per failed component. Changes in counters alone never reset the
transition time. Keep metrics bounded by resource kind and outcome.
Record detailed IDs only in the audit log and status output.

## Expanding the resource set

### R5. Node settings and networking

Implement the first node setting during N3, before the general manifest
command ships. Use the same comparison and conditional-write contract
when exposing it as a manifest. Deliver the remaining network types
after the VNet slice.

| Resource | Tasks | Acceptance test |
|---|---|---|
| Node settings | Start with log level, distinguish runtime and persistent values. Add typed startup service entries. Keep unrelated entries and comments. For interface or listener changes persist rollback state before switching and confirm over the new endpoint | Changing one field preserves the others. Timeout or reboot before confirmation restores the reachable configuration |
| Cluster firewall | Guard by group, firewall ID and rules revision. Reuse `FirewallSet` for a whole ordered policy. Treat rule order as meaningful. Show which ports and flows are affected | Reordering by a concurrent client yields conflict. Reject a partial list. A failed refresh remains pending |
| Local firewall | Scope to API host UUID and policy file version. Commit validated files by atomic replacement. Compare installed rules against disk | A failed write keeps the previous policy. A failed install after persistence is visible and retryable |
| TCP forward | Bind host UUID, VM UUID, TCP port and guest port. Inspect saved mapping and live listener separately. Hold the port through validation and publish | A stopped guest reports deferred activation. Port conflict never takes over another VM's listener. Start, stop and reboot rebuild exactly one mapping |
| VNet port and public IP | Use existing port generation and expected public gateway and port. Bind the NIC to the VM UUID. Keep provider routing changes explicit | A stale assignment cannot redirect a newer port. Migration holds prevent an independent move |

### R6. Volumes, VM configuration and bundles

- [x] **[Volumes](../docs/nosctl.md#declarative-nbs-volumes).** Guard create against name reuse within the NBS group.
  Compare immutable volume ID and current size for growth. Preserve the
  writer generation. Show committed size, replica health and whether a
  guest rescan is needed separately. Leave replica placement to NBS.
  A smaller requested size is blocked. Never reformat a device,
  force-attach, freeze or delete via periodic reconciliation.
- [x] **[VM settings](../docs/nosctl.md#declarative-vm-settings).** Add a version of the saved configuration to
  [vm.config_get and config_set](../src/crates/modules/hypervisor/hv/src/provider.rs).
  Check UUID and the current file version inside the same hold used by
  [store::replace](../src/crates/modules/hypervisor/hv/src/store.rs).
  Preserve comments, unchanged fields and the previous configuration.
  Block during migration, save, clone or removal. Initially modify only
  stopped VMs. Show `RestartRequired` for unapplied CPU or RAM changes
  on a running VM. Never initiate a restart from an ordinary diff.
- [x] **[Multiple resources](../docs/nosctl.md#manifest-directories).** Add a directory of typed files after
  single-object apply passes. Resolve targets before planning. Reject
  duplicate identities, missing dependencies and cycles before writing.
  Order networks and firewall policies before VM attachment, volumes
  before use and forwards after the VM has a stable owner. Respect the
  provider that creates a VM's own volume or port. Avoid creating it
  twice. Execute in deterministic order with bounded parallelism.
- [x] **Partial success.** Persist per-object results. On failure stop
  dependent steps, report independent results and resume from a fresh
  read. Never roll back by deleting pre-existing or shared resources.
  Removing a file leaves its live resource intact. Keep delete, wipe,
  snapshot and key operations explicit with identity checks and audit.

### R7. Resumable drain and membership changes

**Implemented and tested.** The client now [records each confirmed
step](../docs/nosctl.md#planned-retirement) and rechecks the original
ticket, placements and group identities on resume. The three-node
`--retirement` test covers an idle host. A four-host rehearsal with
live guests, storage copies and an independent power controller is
still outstanding.

Use [the node lifecycle](nosctl.md#cluster-lifecycle) for join and
retirement. A drain is a finite operation. Persist a drain generation
on the target and in the services that admit new work. Prevent racing
placements through all entry points. Advance one verified step at a time.

```text
Reviewed → AdmissionClosed → ComputeEmpty → StorageSafe → NetworkReleased
         → GroupsLeft → RegistryRemoved → CleanupVerified
```

Each transition requires the same target node and group incarnations.
Keep the node in maintenance after a failed step. Require explicit
operator action to abandon a drain and reopen admission. Check the
registry and each group again before leaving it. A committed device
drain only changes placement eligibility. Wait for healthy replicas
on remaining hosts, zero required copies on the retiring host and no
active writer there. If evidence is missing, leave membership intact.

A lost join reply requires checking the registry, pending invitation ID
and joining member's durable identity. A lost migration reply requires
checking the NBS writer generation and both VM owners. Report the
original operation ID and last verified step. A controller must never
try to make an unreachable member disappear from the registry.

## Continuous VM management

### R8. Observe placement before enforcing it

The [vmctl implementation](vmctl.md#implemented-ownership-protocol)
covers explicit adoption and prepared standbys. Require an explicit
operator decision to manage each VM. Start with a read-only planner comparing
the proposed placement to actual `hv` reports. Verify its proposals
against the existing hypervisor's CPU, memory, device and migration
checks. Existing VM folders continue to work independently.

- [x] Store the VM UUID, spec generation, desired power state, selected
  host, reservation, restart policy and monotonically increasing owner
  epoch in one replicated placement decision. Append a decision only
  when it changes. Keep unbounded telemetry out of the replicated log.
- [ ] Only the elected vmctl leader proposes decisions. Coalesce wakeups
  by UUID and process one decision per VM at a time. Use a bounded queue,
  periodic full rescan, backoff for transient failures and explicit
  blockers for permanent ones. On a new term rebuild work from committed
  assignments and observations. Drop stale results by owner epoch.
- [ ] Route manual stop and maintenance through durable intent first.
  Suppress restart during a hold, an unresolved move or a failed fence.
  Limit crash loops. Detach from management only through a guarded release
  that preserves the VM and its storage.
- [ ] Integrate with [the migration handover](vm-migration.md). While
  moving, mark the VM busy and allow one transfer ID. Only the handover
  protocol decides who owns the first writable volume. Confirm execution,
  all disks, VNet port generation and the new host before resuming the
  ordinary control loop. Never infer ownership from a copied folder.

### R9. Gate automatic failover on fencing

An API outage can leave a live VM serving requests. Before authorizing
a replacement, the controller needs a quorum-backed owner epoch and
proof that the previous owner cannot execute the VM. Define the lease
clock, renewal, expiry, scheduling delay and pause assumptions. Enforce
loss of execution rights on the entry path, including after a long pause
or reboot. Bound the time to force running vCPUs out of guest mode,
quiesce device work and acknowledge that execution has stopped. An
entry check alone misses a vCPU already running. Where timing cannot
be bounded, require independently verified host fencing. A timeout by
itself is insufficient.

Check storage writer and network port generations as separate conditions.
Reject stale starts and stale completions. Test loss of the leader, a
partition of the previous owner, a suspended owner that resumes, reboot
with old state, delayed replies and a management-only outage. Record
every interval in which a vCPU could execute. The invariant is at most
one host able to execute a managed VM at any instant. Timer-based
failover remains disabled. The implemented path requires an independent
power interlock and a prepared standby. Validate the interlock on the
target equipment before enabling unattended recovery.

## Acceptance and rollout

| Test | Required outcome |
|---|---|
| Fresh create, then three identical applies | One configuration change, one VNI, stable versions and zero subsequent mutations |
| Two operators update the same version | One wins. The other sees conflict and no partial ownership change |
| Delete and recreate under the same name | An old plan and an old waiter both reject the new VNI |
| Lose reply after Raft commit, change leader, restart CLI | Re-read confirms the intended state without duplicate effects |
| Lose quorum before a confirmed read | No creation, replacement, adoption or deletion based on missing data |
| Fail one installation step, keep the same table revision | Status records failure. Keeper retries without another metadata change |
| Restart hv, reload VNet, change underlay only | Old observations expire and the agent verifies the new effective table |
| One affected host offline | Show two of three, return partial status, no second write. Wait succeeds after recovery |
| Change membership while waiting | Refresh the required set and never count an old incarnation |
| Apply a bundle twice after a mid-operation failure | Completed resources are preserved and unchanged. Resume the remaining steps only |
| Dry run as reader, then real apply as reader | No writes in either case. Real apply is refused by the server |
| Replay old log and old snapshots across upgrade | Identical canonical state across compatible members, no writes beyond the supported format |

Build R0–R1 against fixtures first. Ship read-only inspection with
the R2 read methods. Gate changes on the upgrade rehearsal and the
R3 installation checks. R4 completes the first managed resource.
R5–R7 describe independent work that can start as soon as the
corresponding provider supports guarded writes. R8–R9 stay separate
from the standalone CLI release.

- Extend the [Raft state model](../tests/fuzz/raft/src/vnetmetafuzz.rs)
  with a reference planner, conditional updates, legacy commands,
  malformed inputs, replay and old snapshots. Assert unchanged state
  on rejection and stable state after a no-op.
- Exercise descriptors and role filtering with [web tests](../tests/web-test.py)
  and [API tests](../tests/api-test.py). Run the real CLI against the
  existing [three-node hub](../tests/hub.py), including per-node failures,
  operation recovery, JSON output and exit codes.
- Extend [VNet tests](../tests/vnet-test.py) in phases v1b, v2, v3 and
  v4 for metadata, local install, tunnel and public address changes.
  Test actual packet disposition alongside installation reports. Run
  [hypervisor fuzzing](../tests/hv-fuzz.py) on the switch and tunnel.
- Add the relevant [NBS](../tests/nbs-test.py), [storage](../tests/hv-nbs-test.py),
  [cluster](../tests/cluster-test.py) and [migration](../tests/vm-migration-test.py)
  scenarios as those resources arrive. Follow [project gates](../docs/testing.md)
  for both architectures, module teardown and fault injection.
