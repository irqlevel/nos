# vmctl: a cluster's VMs, and the host each runs on

Asked 2026-11-05: a scheduler that starts a VM on a host with room for it,
weighing how full each host is. A component of its own, after NBS. It is
sketched here so that what it will need is kept ready in the plans before
it ([raft.md](raft.md), [cluster.md](cluster.md), [nbs.md](nbs.md)).

See [nosctl](nosctl.md) for the operator interface and the
[reconciliation plan](reconciliation.md#continuous-vm-management)
for adoption, placement, execution rights and the failover gates.
The existing [migration protocol](vm-migration.md) handles an explicit
move. A controller needs to preserve its handover decision.

## Implemented ownership protocol

The current implementation uses the RDB `control` group, the
[external controller](../tools/nosctl/src/managed.rs) or [native service](../src/crates/modules/cluster/control/src/lib.rs) and the [vmctl provider in
hv.ko](../src/crates/modules/hypervisor/hv/src/managed.rs). The separate
module described below is an earlier proposal. See the [operator
guide](../docs/nosctl.md#managed-vms) for commands and deployment limits.

* An explicit adoption of an existing stopped VM reserves the UUID, name
  and capacity. The creation revision identifies the immutable spec.
  Each host checks the original configuration digest under the folder
  lock before acknowledging its binding and checks it again on boot.
  The desired decision's modification revision is the execution epoch.
  Direct starts and restores check the marker after taking the name.
* A power job rechecks the owner, member, CPU, RAM and UUID. Its permit
  is a conditional transaction against the decision, previous attempt,
  durable bindings and controller lease. Only a new power decision resets
  the persistent attempt budget. The host suppresses autonomous guest
  reset recovery while managed.
* For `restart=anywhere`, prepare a backup at adoption. The client can
  select a healthy host with available capacity. The primary can send
  the configuration and seed directly to that reserved host over IPC.
  The standby verifies both digests before acknowledging the binding.
  The `standby` phase of `nbs-test.py` exercises this path in QEMU.
  A lost API never transfers ownership.
  An independently verified persistent power cut allows freezing the
  original decision. Fresh evidence against that freeze permits a
  one-way transfer. The host checks volume IDs and uses generation-bound
  NBS handover. VNet checks group UUID, port ID and previous generation
  in the replicated command. A stale delivery after a move away and
  back cannot claim the new port.
* With external fencing, no timing assumption about a paused vCPU is
  needed. The interlock must remain in force across controller failure.
  Releasing it while an old execution context might resume violates the
  contract. Every boot must honor the durable marker. There is no
  timer-only ownership change or automatic failback.
* `nosctl vm relocate` moves a stopped guest once to its prepared
  standby. Both name reservations must attest quiescence at the same
  stopped revision while the bindings are durable. The handoff deletes
  prior disk proofs and records the UUID alongside the new owner in one
  transaction. The target can only open idle disks or its own previous
  session after reboot. `nbs-test.py --phase relocate` checks the guest
  heartbeat, old permit refusal and disk and port generations.
* [Live migration](../docs/nosctl.md#moving-a-managed-guest) for local
  restart policies keeps both capacity reservations during handover.
  A moving decision prevents power reconciliation. Settlement requires
  proof of the running UUID under the destination slot lock. The
  `live` phase covers stale attempts and successful ownership transfer.
  The [balancer](../docs/nosctl.md#capacity-and-balancing) uses the same
  protocol when the operator opts in.
* The four-guest `nbs-test.py --phase ha --arch x86_64` test runs a guest
  emitting serial pulses. The harness kills its owning QEMU process,
  verifies termination, transfers ownership and reboots the original
  host from the old disk. It checks NBS and VNet generations, rejected
  stale jobs and the single surviving guest. The TLS fixture independently
  checks the controller adapter, a failed proof and recovery of a frozen
  decision. Physical BMC and power-distribution integrations remain
  deployment-specific.

## One-shot placement in nosctl

[Automatic create](../docs/nosctl.md#automatic-vm-placement) uses
`vm.capacity` to filter by CPU and memory before checking storage and
network on a bounded shortlist. The selected host repeats the checks in
its create job. This works over the existing registry and per-host API.
It does not keep desired state, reserve resources for powered-off VMs or
initiate recovery. Adoption is a separate, optional operation.

## Where it starts

- **A VM belongs to a host today.** Its folder, `/vms/<name>/vm.toml`, is on
  that host's root, and that host's hv starts it (`hv start`). Its CPUs go on
  the cores the host's `hv::place` gives it: whole cores of its own by
  default (`Cores::Own`), shared only when asked. Its memory comes from the
  huge pool or the heap. `modules/hypervisor/hv/src/cores.rs` decides and takes those
  holds under one lock.
- **Inventory** comes from each host's API. The panel and nosctl combine
  observations without assuming a durable cluster owner.
- **What it will stand on**: the raft crate; the registry (hosts, labels,
  maintenance); ipc; NBS, whose disks belong to no host; and later the VM
  networks across hosts (ipc.md), whose networks belong to no host either.

## What it is

- **`vmctl.ko` on every host**: a Raft group of its own (the raft crate's
  `rsm`). Its state:
  - every VM of the cluster: its definition (what a vm.toml says today),
    what it should be doing (running or stopped), the host it is placed on,
    and a generation;
  - each host's capacity as the host last reported it, and what is reserved
    on it.
- **The scheduler** is its leader's controller, as NBS's repair is:
  level-triggered, over a pure `place(state, vm) -> host`, deterministic and
  fuzzed.
- **An agent on every host**, in hv since hv runs the VMs, makes the host do
  what the state says of it. It starts what is placed there, stops what is
  not, and reports what runs and how much room is left.

## Where a VM goes

A host is a candidate only if:
- it is up, and not in maintenance (the registry's flag);
- it has room: free whole cores for the VM's vCPUs, counted as `hv::place`
  counts them, and the memory -- the huge pool's free 2 MiB pages, where the
  VM asks for them;
- it has what the VM needs that only some hosts have. A device disk
  (`part:`, `disk:`) or a file disk pins a VM to its host, and so does a
  host-local network; NBS disks and networks across hosts do not;
- its labels match the VM's: `gateway` for a VM with a public address, a
  rack;
- no other member of the VM's anti-affinity group is there -- three
  Kubernetes control-plane VMs on three hosts, say.

Among the candidates:
1. Hosts that hold replicas of the VM's NBS root volume come first, so its
   reads stay local.
2. Then, by the cluster's policy, either the emptiest host -- *spread*, the
   default, so that a lost host takes as few VMs with it as can be -- or the
   fullest that fits -- *pack*, so that big VMs still find room.
3. Ties are broken by a hash of the VM's id.

Room is reserved as the placement is committed, so two VMs never get the
last core of one host. The host's agent then places the VM exactly
(`hv::place`) and takes its holds. Where the controller's guess was wrong,
the agent says no, and the VM goes to the next host.

## A VM restarted where its host died

- **A VM's `restart`**: `never`, `here` (on its own host only), or
  `anywhere`.
- **Fence first, restart second.** A replacement needs proof that the
  previous host can no longer execute this VM. The proposed 20 s renewal
  window and 30 s restart delay are timing experiments. Neither proves
  fencing. Check execution rights on every vCPU entry, including after
  a pause or reboot. Independently validate the NBS writer generation
  and VNet port generation. Keep automatic failover disabled until
  [the fencing tests](reconciliation.md#r9-gate-automatic-failover-on-fencing)
  pass.
- **A host back** with VMs that are placed elsewhere now stops them: its
  agent goes by the state.
- **The VM's network** (the VM networks across hosts, later) moves its port
  with it, so its address answers at the new host.

## The API and the panel

- `vm create` without a host: the controller places it. Any host's API
  takes the call and forwards it over ipc -- the same cluster-wide API the
  CSI driver wants (nbs.md, "Later: Kubernetes on NBS").
- The panel's hosts page shows each host's room and its VMs, from the
  controller rather than from asking every host.

## Original live migration proposal

A running VM moved to another host, its memory copied while it runs. Its
disk on NBS and its network across hosts need not move. Live migration is
what maintenance as evacuation and rebalancing are built from. Its plan:
[vm-migration.md](vm-migration.md).

## Kept ready for it now

- The raft crate is generic ([raft.md](raft.md)).
- The registry has hosts' labels, and a maintenance flag that NBS and
  vmctl both read ([cluster.md](cluster.md)).
- NBS says which hosts hold a volume's replicas, for locality, and fences a
  volume's writer by its attach generation, the backstop for HA
  ([nbs.md](nbs.md)).
- hv's placement (`hv::place`) is a pure function already, and hosts will
  report their capacity in its units.

## What hv will need

- To run a VM from a definition it is handed (the controller's), not only
  from a folder of its own.
- Its capacity as a read: free cores by topology, the huge pool's free
  pages, memory.
- Names unique in the cluster, not only on a host; the controller enforces
  that. A VM's UUID is its own already.

## Tested

- **A fuzz target** for `place` and the controller against a model of
  their own, with hosts failing, partitions and leases. It holds that room
  is never exceeded; that the constraints hold; and that a lost host's VMs
  are started again once, and never run twice.
- **`vmctl-test.py`** on `tests/hub.py`:
  - VMs placed across hosts by room;
  - a host killed, and its VMs started elsewhere after the lease;
  - a partitioned host stopping its own VMs;
  - a host back, stopping the VMs placed elsewhere.

## Steps, after NBS

- **V1**: the state, the scheduler and the agents; VMs made and started
  where there is room.
- **V2**: HA: leases, fencing of its own, restarts elsewhere.
- **V3**: live migration, then maintenance as evacuation, and rebalancing.
