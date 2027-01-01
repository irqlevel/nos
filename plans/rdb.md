# RDB, replicated metadata for NOS

**Decision, 2026-12-31.** Build a reusable, bounded, ordered byte key/value
store on [Raft](raft.md). The unit of consensus, ordering, recovery and
atomicity is **one database instance**. Multiple services can share one
instance. A service can also provision its own instance, voters and log.
RDB stores metadata. Disk contents, image downloads, console output and
high-frequency telemetry stay outside the replicated state.

The [operator guide](../docs/nosctl.md#rdb-deployment) documents the
implemented interface. The architecture below includes longer-term targets.
[Managed placement and sharded transactions](#managed-placement-and-sharded-transactions)
describe the current protocol across instances.

## Runtime integration update

The [module client](../src/crates/modules/cluster/rdbclient/src/lib.rs) uses
pinned local or remote replicas. [control.ko](../src/crates/modules/cluster/control/src/lib.rs)
provides the native lease candidate, local execution agent and capacity
scheduler. The external worker still handles cross-host fencing and
multi-step workflows. With `controller run --operations-only` its separate
observer lease guards journal checkpoints while native agents retain
power authority. Bound provisioning reserves aliases in control.
[Portable application snapshots](../docs/nosctl.md#application-snapshots)
restore to a fresh group. Shard receipt cleanup requires an explicit epoch
change. The design below also includes future work, particularly coordinated
whole-service recovery, larger directories and online repartitioning.

## Boundaries and ownership

```text
nosctl  ── HTTPS ── api.ko ── control.ko ── rdbclient
                                  │             │
                typed operations  │             ├── local IPC
                                  │             └── ipcnet to a serving member
                       hv / NBS / VNet          │
                                             rdb.ko
                                    ┌───────────┴────────────┐
                                    │ instance A             │ instance B
                                    │ group A, log A         │ group B, log B
                                    │ snapshots A, state A   │ snapshots B, state B
                                    └────────────────────────┘
```

* [`common/cluster/rdb`](../src/crates/common/cluster/rdb/src/lib.rs) owns
  deterministic transactions, queries, key metadata and snapshot bytes.
  No IPC, credentials, clocks, elections, VM types or kernel dependency.
* [`raft::rsm`](../src/crates/common/cluster/raft/src/rsm.rs) owns ordering,
  sessions, deduplication within a session, read barriers, log replay and
  snapshot transport. Reuse its `DiskLog`, membership changes and recovery.
* `rdb.ko` will own a bounded table of local instances, admission, sender
  validation, queues, disk paths, metrics and lifecycle. One load of the
  module can serve several independent databases. A host without a replica
  needs only the client and a route to an enrolled member.
* `control.ko` will own the typed resource schemas, field validation,
  placement, authorization, idempotency records, operation steps and retries.
  It can split into controllers by resource or partition. A leader change
  in storage must not by itself grant a worker authority to start a VM.
* Keep the existing cluster registry as the authority for node identity
  and IPC trust. No dependency on RDB during registry bootstrap. NBS remains
  authoritative for writer generations, replicas and disk fencing. VNet
  remains authoritative for ports, gateway bindings and table revisions.
  A record in `control` alone cannot prove a VM is running or a source is
  fenced. See [nosctl](nosctl.md) and [reconciliation](reconciliation.md).

### Instance versus namespace

Start with `control` on three voters across independent failure domains.
Keep the VM, placement, capacity, reservation and operation keys that must
change together in this **same** instance. Prefixes separate owners and
access policies. Use a separate database for independent durability,
quorum placement, performance isolation or recovery policy. Creating a
database per VM, tenant or host multiplies idle elections, logs and tasks.

A name is a human alias scoped to the registry. The durable identity is
`(registry UUID, database UUID)`. Generate a fresh nonzero 128-bit database
UUID on creation, also used as the Raft group ID. Pin the UUID in the
local manifest, every request, route, typed resource reference and snapshot.
A member has its own non-reusable incarnation, distinct from the host's
registry node number. A new database under a retired name gets a new UUID.
An application using two registries keeps distinct trust contexts.

### Provisioning and routing

1. A verified admin selects the bootstrap hosts and limits. Use a
   registry CAS on the alias and creation ID to reserve the name and UUID.
   The registry needs only a small versioned directory with lifecycle,
   seed hints and tombstones. Keep resource records and per-write routing
   updates out of it. Earlier experiments can pin a static manifest by UUID.
2. Persist `/var/rdb/<uuid>/member` and the per-incarnation log in the
   instance's own directory, using the existing durable member-file protocol.
   Create one initial leader, add learners from the existing group, wait for
   applied progress and promote one at a time. Advertise `Ready` after
   the intended configuration is committed. A retry of provisioning must
   discover the same UUID and members. Never bootstrap from a missing log
   beside an existing begun marker.
3. [`raftmember::App`](../src/crates/modules/cluster/raftmember/src/lib.rs)
   currently has a compile-time mailbox name. Introduce a runtime
   registration path with a short UUID-derived mailbox per group and a
   full UUID inside the envelope. Check the IPC name bound and collisions
   before provisioning. Keep existing static callers compatible. If the
   mailbox quota limits density, use one authenticated demultiplexer and
   bounded per-group queues, preserving sender and reply routing. Reuse
   [offered membership](../src/crates/modules/cluster/raftmember/src/offered.rs)
   with explicit instance dispatch for join, transfer, remove and recovery.
4. A client starts with any seed, verifies registry, group and incarnation,
   follows bounded leader hints and refreshes stale routes. Only a
   quorum-confirmed group view proves current membership. Reject a stopped
   member, a missing group, conflicting layout or mismatched format floor.
   Set deadlines and back off with jitter. Only the client uses time here.
5. On removal freeze new proposals, drain inflight requests, verify snapshots
   and surviving quorum, transfer leadership, change one membership at a
   time and verify actual voters. Unregister the mailbox and release files
   after the runner has stopped. Retain tombstones. Explicit destruction
   requires the UUID and operator confirmation. Quorum loss requires
   deliberate recovery and fencing of old members. A restore to a divergent
   history uses a new UUID so old CAS tokens and watchers cannot follow it.

## Transaction model

### First executable contract

A transaction is a bounded **compare / then / else** program encoded as a
single Raft command. All predicates are ANDed against one immutable pre-state.
The selected branch is an unordered set of unique-key mutations. Validate
both branches structurally before evaluating anything. Calculate the
selected branch's post-state and quota delta before publishing any write.
No intermediate mutation is visible. There is no I/O, arbitrary code,
unbounded loop, host-local choice or lock waiting in apply.

| Primitive | Semantics |
|---|---|
| `Revision(r)` | Whole-instance last mutation revision equals `r`. Protects a predicate read including phantoms, at the cost of conflicts on unrelated writes |
| `Modified(k, r)` | CAS on last change. Zero means absent. A deleted and recreated key gets a new creation and modification revision |
| `Created(k, r)` | Match the particular creation across later updates |
| `Value(k, bytes)` | Exact byte equality on an existing key |
| `Empty(prefix)` | No matching key at commit. A seek and one comparison suffice |
| `Put(k, bytes)`, `Delete(k)` | Upsert or remove. Identical writes and missing deletes have no effect |
| `Add(k, delta, min, max)` | Checked signed delta on an existing eight-byte unsigned little-endian counter. Reject missing, malformed, overflow, underflow or out-of-range results for the whole branch |

A failed comparison selects the fallback branch, which defaults to empty.
A failed mutation aborts the transaction, including fallback writes. A
key may occur in both branches. A transaction cannot write one key twice
in a branch. Counters do not implicitly start at zero. The compact response
reports the selected branch, last mutation revision and number of changed
keys. Reads use a separate query and never spill large values into Raft's
session response cache (currently 1,024 bytes per answer).

Use the committed Raft index for all changes in one transaction. Revisions
can have gaps due to membership, sessions, refusals and no-ops. A key
stores creation revision, last modification revision and version since
creation. Version increases once per actual change. A new key starts at
one. Never use version alone for CAS across deletion. Deletion of the last
key preserves the database revision. Revisions are comparable only inside
one database history.

A quorum read goes through `Rsm::read` or a confirmed read index followed
by a view applied through that index. Local inspection is explicitly stale.
A scan sorts arbitrary binary keys lexicographically, includes the prefix
itself and resumes strictly after the last returned key. Pin the revision
on continuation. On any intervening change discard the partial list and
restart. This first version retains no historical MVCC reads. An empty
prefix lists the instance subject to caller access rights.

### Example, reserve a VM exactly once

The controller first reads the selected VM spec, host incarnation and
capacity. A reservation is a commitment distinct from an observed free
memory sample. Maintain allocatable capacity and outstanding claims under
the same policy so sampling never gives a reserved slot back.

```text
IF Modified(vm/<uuid>/spec, spec_revision)
   AND Value(node/b/identity, expected_incarnation)
   AND Value(node/b/admission, open)
   AND Modified(node/b/capacity_epoch, observed_capacity_epoch)
   AND Modified(vm/<uuid>/owner, 0)
   AND Modified(reservations/b/<uuid>, 0)
   AND Modified(operations/<operation_id>, 0)
THEN
   Add(node/b/available_cpu, -8, 0, cpu_limit)
   Add(node/b/available_memory_mib, -16384, 0, memory_limit_mib)
   Put(reservations/b/<uuid>, claim)
   Put(vm/<uuid>/owner, placement)
   Put(operations/<operation_id>, pending_start)
ELSE
   []
```

A full destination aborts all five mutations. Two schedulers racing for
the same VM can commit at most one claim. A lost reply is resolved by
reading the immutable operation ID and matching the request digest. A new
session must never blindly replay an unguarded increment. On definitive
failure release the exact reservation and restore both counters in a
second guarded transaction. An unknown start outcome requires evidence
from the owner and storage before releasing capacity.

### More complex transactions

1. **Optimistic client transactions.** Read a consistent set, compute
   locally, issue a single conditional batch with the key revisions of
   *every* dependency. A mixed revision scan must retry. Use the database
   revision guard for arbitrary range predicates initially. For a hot
   prefix maintain a sentinel key touched by every insert, delete and
   predicate-affecting update in the same transaction. Enforce that rule
   in the only authorized writer. Validate range epochs to detect phantoms
   and write skew. Limit retries and return a conflict on contention.
2. **Read-dependent programs.** Add a versioned, bounded expression tree
   for OR, NOT, typed comparisons, conditional branches and copying fields
   between keys only after concrete workloads require it. Specify pre-state
   versus read-your-writes, integer widths, missing values, error handling,
   maximum depth, instruction and byte budgets. Admit programs by worst-case
   cost. No scripting runtime or network callbacks inside consensus.
3. **Indexes.** Encode secondary indexes as explicit keys. Claim a unique
   VM name with `Modified(name/<tenant>/<name>, 0)` and update its index,
   primary object and operation in one transaction. Enforce tenant and
   prefix access on predicates, reads, both branches and watch replay.
4. **Long jobs.** Persist desired state, step, owner epoch, request ID
   and expected resource generations. Workers claim steps by CAS, perform
   one external effect, then persist its receipt conditionally. Rekey or
   lease expiry alone cannot fence an old worker. Each side-effecting
   service must reject obsolete epochs or provide a single-owner proof.
   A new worker inspects actual state before resuming. For migration verify
   the VM UUID, writer generations and VNet binding. A failed drain keeps
   admissions closed until the operator explicitly resolves it.
5. **Across independent groups.** Default to colocating invariants or
   resumable workflows with reservations. There is no global serial order
   across RDB, NBS and VNet. An optional later atomic multi-shard protocol
   needs durable prepare records, replicated coordinator decisions, strict
   two-phase locking of read, write and predicate ranges, a canonical lock
   order, idempotent resolution and recovery of in-doubt transactions. A
   timeout alone cannot abort a prepared write. Reads must resolve intents
   or wait. Loss of coordinator quorum can block progress. Test partitions
   at every phase before offering that API. External VM and routing changes
   are still outside the atomic commit.

## Scaling and resource budgets

* **Separate compute and consensus.** A hundred compute nodes need no
  hundred-voter group. Three voters tolerate one unavailable voter and
  five tolerate two. Place across racks or power domains. Adding voters
  increases replication work. Use learners for catch-up, limit concurrent
  snapshot transfers and promote only after progress checks.
* **Read path.** Cache revisioned inventory at controllers. Start with
  linearizable reads and bounded prefix pages. Batch read barriers.
  Prefer leader-local scheduling decisions with a final CAS. For
  observability allow explicitly stale reads returning group and applied
  revision. Use targeted capability probes after filtering by CPU and RAM.
  Avoid per-VM fan-out to every host.
* **Write path.** Each group has a single ordered apply stream. Batch only
  independent requests with separate results and deduplication. Bound queue
  depth, request size, work per turn, pending reads and inflight bytes per
  principal and group. Give heartbeats and apply priority over snapshot
  copying. Coalesce status updates, write material state changes and keep
  raw heartbeats, counters and traces out of the log.
* **Local index.** Use sorted copy-on-write leaf pages. A reader or snapshot
  pins a root. Binary search the directory and then a leaf. Mutations
  copy shared directory references once and only the affected leaves and
  their neighbors. Values are reference counted. The flat directory still
  costs O(number of pages) when shared or split. Benchmark before adding
  another level. Cap retained roots and slow readers.
* **Storage sizing.** Start in RAM with the existing WAL and incremental
  snapshots. Bound keys, encoded data and request sizes separately.
  Account for the live index, allocator overhead, frozen pages, cached
  snapshots, incoming restore state, session table, replication buffers
  and log compaction overlap. The encoded quota is no heap guarantee.
  A host must reserve headroom for all its groups before admission.
  [`raftmember::snapshot_limit`](../src/crates/modules/cluster/raftmember/src/lib.rs)
  is per host. Refuse an undersized candidate before it joins.
* **Many groups.** Initially use one runner per active group with explicit
  per-host limits. Measure idle ticks, mailbox count, stack memory, snapshot
  bandwidth and fsync latency. At high density schedule groups fairly on a
  fixed worker pool, avoid holding locks across disk waits, and stagger
  maintenance. Independent logs must not share failure state.
* **Sharding.** Start with one control group. Track p50/p95/p99 commit,
  read and apply latency, queue depth, retained bytes, copied pages,
  conflict rate, follower lag, restore time and client retries. Test
  increasing hot-key skew, snapshot under writes, network delay, slow disks,
  3/5 voters and 1/10/100 colocated groups. Split by placement cell or
  tenant only after measuring a bottleneck. Keep a node's capacity and
  claims together. A directory maps ranges to UUIDs and epochs. Moving a
  range needs a consistent copy, change replay, a fenced write cutover,
  verified handoff and a stale-route refusal. A global secondary index
  needs its own consistency contract. One hot key cannot be scaled by
  adding shards. Use capacity budgets delegated to cells when justified.

### Initial limits and failure behavior

| Item | RDB1 |
|---|---:|
| Key | 1–256 bytes |
| Value | 0–8 KiB |
| Transaction | 32 KiB including framing, 64 predicates, 64 mutations per branch |
| Read page | 128 rows and 32 KiB including framing |
| Instance | 65,536 keys and 16 MiB encoded rows |
| Leaf | 64 rows, half-full minimum except a sole leaf |

These are initial protocol bounds, not measured throughput. All replicas
enforce the same limits. Local pressure must reject proposals *before*
consensus or stop the member. It cannot change a committed result.
Snapshot restore checks magic, UUID, lengths, ordering, versions, quotas
and exact exhaustion, then swaps a fully validated state. Canonical bytes
are independent of the in-memory split history. Raft supplies storage
checksums. No single allocation should approach the 512 KiB heap block
limit. Format changes require an agreed feature floor before new log
entries or snapshots are emitted. Reject unsupported restore formats.

## Watches, leases and recovery

* First deliver a bounded revisioned change stream. Group every transaction's
  changes under a single revision. Store deletes as events. A reconnect
  resumes *after* the last fully processed revision. Define a history floor
  and return `Compacted` with a rescan requirement when the cursor is too
  old. Pin a snapshot or retry the revisioned list, then watch from it.
  Close lagging consumers without blocking Raft. Never infer absence from
  a partial list or an expired watch.
* Use committed lease grants, epochs, renewals and explicit expirations.
  A leader can schedule expiry outside apply with conservative timing on
  takeover. Replicas never use their local wall clocks to decide expiration.
  Include the expected renewal generation in the expiry command. Lease
  loss gives another worker permission to attempt a claim. Use fencing at
  the resource before transferring exclusive ownership.
* Store small typed operation receipts with bounded retention. A client
  recreating its session consults these records by operation ID. A reply
  timeout means unknown. Keep pending operations until resolved. Never
  persist credentials, signed download URLs or user data in the journal.
  Rebuild controller queues from durable state after election. Sessions
  alone handle only their own retry window.

## R0 measurements

On 2026-12-31 the release build on macOS arm64 passed the Raft gate,
including 100 RDB seeds of 500 operations against a separate ordered map.
The targeted scenarios cover quota rollback, malformed requests, instance
isolation, a frozen view under deletes, stale pagination, a delayed follower,
leader transfer and duplicate submission after snapshot recovery.

Reproduce with `python3 tests/raft-test.py`, followed by three invocations of
`out/raft-test/release/raft-fuzz rdb-load --trace`. The table gives the
median of three runs for each statistic. The workload and all assertions
are in [rdbfuzz.rs](../tests/fuzz/raft/src/rdbfuzz.rs).

| In-process workload | Attempts/run | Attempts/s | p50 µs | p95 µs | p99 µs |
|---|---:|---:|---:|---:|---:|
| Read one of 1,000 keys | 50,000 | 2,138,881 | 0.458 | 0.500 | 0.541 |
| Read one of 10,000 keys | 50,000 | 1,840,813 | 0.500 | 0.584 | 0.625 |
| Read one of 50,000 keys | 50,000 | 1,621,501 | 0.583 | 0.750 | 0.875 |
| Put into 50,000 keys | 50,000 | 1,196,779 | 0.792 | 1.042 | 1.292 |
| Put while a frozen root is retained | 50,000 | 1,157,737 | 0.792 | 1.084 | 1.500 |
| Revision check, two counters and two records | 50,000 | 846,404 | 1.166 | 1.208 | 1.250 |
| Eight threads racing on one revision | 40,000 | 181,196 | 1.917 | 14.667 | 22.542 |
| Three Raft voters, 1,024-key working set | 20,000 | 268,072 | 3.542 | 4.542 | 5.500 |

Single-key values are 128 bytes. Some random puts can be no-ops.
The 50,000-key snapshot was 8,200,032 bytes. Streaming it into memory
took 3.36 ms and restoring it took 6.36 ms. The eight threads synchronized
each round before attempting CAS under a mutex. Exactly 5,000 attempts
won and 35,000 conflicted. Throughput includes barrier time, latency samples
exclude the barriers. The last row uses synchronous in-process message
delivery and MemStorage through quiescence. Each run checked convergence
after four leader snapshots. All earlier rows measure the state machine
directly. These figures exclude durable I/O, network, TLS and host API
cost. Measure those separately before sizing a deployment.

## Integration and virtual-disk results

The branch also implements [rdb.ko](../src/crates/modules/cluster/rdb/src/lib.rs)
and a [management API](../src/crates/modules/cluster/rdb/src/provider.rs).
See the [operator guide](../docs/nosctl.md#rdb-deployment) for commands.
R0 is implemented. R1–R4 are partially implemented. Runtime mailboxes use
a configured slot name for offers, then validate the group UUID in Raft
traffic. Each host configures its slots before module load. The alias catalog is in the pinned control group. User transactions write the `user/` namespace.
Typed checkpoints use `operations/`, `resources/vnet/` and `reservations/`.
The scheduler serializes in-flight managed creates per host and name.
Adopted VMs also reserve CPU and memory on each authorized machine.

On x86-64 QEMU TCG, `python3 tests/nbs-test.py --phase retire --arch x86_64`
ran four NOS guests including three voting RDB members. Each voter received
one request per round over the test shell and management bus. All three
attempted the same compare-on-absence with different values. In 40 rounds
120 attempts took 2.53 seconds, 47.5 attempts/s. Median latency was 62.70 ms,
p95 64.60 ms and p99 85.79 ms. Exactly 40 commits succeeded and 80 requests
conflicted. All three members returned the same winners over paged reads.
The original leader was removed, with existing keys and versions preserved.
A second run under concurrent test load took 3.23 seconds for 120 attempts
(37.2/s, p50 64.64 ms, p95 108.45 ms, p99 130.53 ms) with one winner
per round and no lost writes.
This closed-loop test includes UDP shell polling, virtual disks, IPC and
consensus. It measures the complete test path under emulation.

On 2027-01-01, the [three-host HTTPS gate](../docs/testing.md#native-nosctl)
ran on macOS ARM64 with three x86-64 QEMU TCG guests and the native
debug client. In 32 rounds, three processes each sent a two-key
transaction to a different voting member. The winning transaction
wrote the member name and incremented one shared counter. There were
32 wins and 64 conflicts in 4.60 seconds (20.89 attempts/s, median
134.3 ms and p95 157.6 ms). This includes CLI startup, fresh TLS sessions
and quorum reads. Other tests were active on the same machine.

After the timed rounds the gate stopped the current leader, elected a
new leader and committed one more winning transaction through the two
survivors. The original host restarted on its existing disk. All three
members returned 33, every winning value and its modification revision.
Both join records remained complete. Reproduce with
`python3 tests/cluster-test.py --arch x86_64 --nosctl out/nosctl/debug/nosctl --rounds 32`.

The universal macOS release build from `953f5e53` ran 256 rounds of
the same test. The three clients made 768 attempts in 34.58 seconds
(22.21 attempts/s, median 124.1 ms, p95 150.2 ms). Exactly 256
two-key transactions won and 512 comparisons failed. The two remaining
voters elected a leader and committed the 257th winner after host `a`
stopped. After its restart, paged reads from every member returned all
257 winning values and their original modification revisions. The
counter was 257 everywhere and both admission records survived.
These timings cover the emulated end-to-end path with one outstanding
request per client. The leader change and recovery checks were untimed.

```sh
python3 tests/cluster-test.py --arch x86_64 \
  --nosctl out/nosctl-macos/nosctl-macos-universal --rounds 256
```

The native API gate initializes two databases through pinned HTTPS, verifies
independent keys and CAS, reads operations from a second client, checks
VM admission release and VNet intent, and reboots the original disk.
The browser test checks tracking a VM job and excludes its URL from RDB.
Authentication, enrollment and metrics remain local to the panel.

## R3 implementation and verification

[Watch pages](../src/crates/common/cluster/rdb/src/watch.rs) provide
key invalidations and tombstones from confirmed state. The local
window is bounded by both event count and revision count. Snapshot restore
forces a rescan for older cursors. [Leases](../src/crates/common/cluster/rdb/src/lease.rs)
use the creation revision for the epoch and the modification revision for
a conditional renewal, revocation or expiry. [Leader maintenance](../src/crates/modules/cluster/rdb/src/maintenance.rs)
limits expiry batches to 16 leases. The operation history sweep examines
16 records per step, retaining the 512 most recent completions. All
maintenance proposals use the ordinary conditional transaction format.

The [operator guide](../docs/nosctl.md#background-observation) describes
the optional worker. It recovers evidence for ordinary jobs and drives
explicitly managed power requests and pending shard decisions. Destructive
administrative steps with an unknown outcome still need human review.

With watch tracking enabled, three release runs of `rdb-load` on macOS
arm64 measured 262,321–266,299 operations/s on three in-memory voters,
p99 5.42–5.92 µs. All three converged after four leader snapshots.
Every eight-thread run had 5,000 successful writes and 35,000 conflicts.
The four-guest TCG rerun completed 120 attempts in 2.82 s, with 40
winners, p50 63.40 ms, p95 84.32 ms and p99 85.35 ms. The two
remaining voters observed a renewal and an expiry after the original
leader retired. An older revision could not revoke the renewed lease.

## Managed placement and sharded transactions

[Resource accounting](../src/crates/common/cluster/rdb/src/placement.rs)
compares both budget revisions and debits logical CPU and memory in the
same transaction as the name, UUID, spec, initial decision and HA resource
indexes. [Typed transitions](../src/crates/modules/cluster/rdb/src/provider/managed.rs)
compare the current decision and lease incarnation before granting a
power attempt. A full host or conflicting owner aborts the whole write.
A release requires a stopped decision and host quiescence receipts. The
last owner's release record makes a lost unbind retryable. See the
[host protocol](vmctl.md#implemented-ownership-protocol).

[Sharded databases](../docs/nosctl.md#sharded-databases) implement a
coarse-grained form of strict two-phase locking for an explicit logical
key space. [The coordinator](../tools/nosctl/src/shard.rs) is a client of
replicated state. Its process can die between any two messages.

1. An idle catalog row carries a fixed ordered directory. Allocate a
   monotonically increasing sequence by CAS. Atomically switch `I` to
   `P`, persisting the full program and its request ID and fingerprint.
   This locks the complete namespace including absence predicates.
2. Visit involved groups in directory order. One participant transaction
   compares the previous marker and every observed key revision, reserves
   the final value bytes under longer temporary keys and records `P` with
   the sequence. A committed marker is idempotent for that phase. A newer
   marker rejects old packets. An abort can fence even a group which
   never prepared. Markers are fixed-size rows allocated at provisioning.
3. CAS the coordinator from `P` to `C` after all prepares, or to `A` on
   a negative vote. An RPC timeout alone cannot decide anything. Retry
   the original program to resolve an uncertain prepare. No participant
   may abandon a prepared value on a timer.
4. Commit promotes staged data and drops the temporary rows atomically
   with the participant marker. Abort drops temporary rows and advances
   the fence. After every participant resolves, publish `I` and the result
   fingerprint together. Only this last step unlocks the logical database.
   Retry the same ID and body to recover a lost final response.
5. Reads require `I` before fetching, then recheck the same modification
   revision before printing any rows. A concurrent complete transaction
   also changes the revision, preventing mixed results.

Both the RPC and the physical rows belong to the trusted coordinator.
Application access uses the logical API. Direct manipulation of internal
rows, Byzantine administrators, lost majorities and independent restores
of participating histories are outside the protocol. Preserve the
directory, coordinator and every participant together during recovery.

The TLS simulation interrupts clients after each of seven durable writes
for a two-group transfer, including after just one promotion. It checks
reader blocking, cross-client recovery and exactly-once balances.
Four clients also race transfers from the same observed key revisions.
One wins. Retries of the three losers abort without changing either
account. The NOS HTTPS gate exercises both groups on real virtual disks, including
a failed second prepare. The protocol scales value placement across
groups. The catalog serializes writers per map and keeps receipts until
explicit future compaction. Online rebalancing, fine-grained locks and
automatic splitting still require separate capacity and failure tests.

### End-to-end transfer cost

A 2026-12-31 run on macOS ARM64 used the universal release build of
`nosctl` and one x86-64 NOS guest under QEMU 10.2.0 TCG. The
`control` and `extra` groups each had one voter on that guest with
their own persistent logs. The test transferred one unit between the
same two keys, reversing direction each time. All 40 transfers committed
in 45.50 seconds (0.88 transfers/s). The median was 1,134.57 ms, p95
1,188.59 ms and the slowest sample 1,205.10 ms. Replaying the final ID
left both balances unchanged.

Reproduce after building the x86-64 image and client. Set
`NOSCTL_BIN` to the release binary.

```sh
NOSCTL_SHARD_ROUNDS=40 python3 tests/api-test.py --arch x86_64 --tcg
```

The [timing interval](../docs/testing.md#native-nosctl) includes repeated
process launches, TLS setup and the complete seven-write protocol.
This measures one sequential administrative client on an emulator.
Measure a persistent client and multi-host quorums separately before
using the result for production capacity planning.

## Implementation sequence

| Stage | Deliverable and exit test |
|---|---|
| R0 | `no_std` KV, conditional transactions, ordered pages, bounded codecs, streaming snapshots, actual Raft RSM tests. Compare against an independent model, reject foreign instances and malformed commands, test replay and read barriers |
| R1 | Kernel instance manager, runtime mailbox addressing, manifests, provisioning, membership and per-instance disk budgets. Run two groups on overlapping hosts, isolate a failed log, transfer a leader, reboot and restore |
| R2 | `rdbclient` with local and remote routing, typed control-plane service, role checks and read-only diagnostics in `nosctl`. Verify stale routes, missing quorum, backpressure and mixed versions. No unrestricted raw writes to service prefixes |
| R3 | Durable operation records, watches, compaction, controller claims and fencing. Kill a client and a worker at every step. Resume from a second workstation. A repeated request makes one external change |
| R4 | Scheduler capacity reservations, VM desired state and drain workflows. Race schedulers and maintenance, exhaust a resource and verify no partial placement. Compare committed intent with applied host state |
| R5 | Measure group density, contention and restore cost. Add range epochs, bounded richer transactions, MVCC or sharding only with a measured workload and failure tests |

The proposed operator interface starts with `nosctl db create control
--nodes a,b,c`, `db list`, `db status control`, `db member add/remove` and
`db snapshot`. Keep production resource changes behind typed providers.
A successful database write reports **committed**. A controller reports
**ready** only after observing the required effects on the target systems.
