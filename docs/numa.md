# NUMA

A machine of two or more sockets is not one memory: each socket has its own
controllers and its own DIMMs, and a CPU reaches the other socket's through
the link between them, slower and narrower. The firmware says which CPUs and
which memory are near each other -- a NUMA node -- and how far the rest is,
and the kernel keeps a task's memory, the pages it zeroes and a guest's RAM
on the node of the CPUs that use them.

What it is worth, on Newton, a Supermicro X10DRi of two Xeon E5-2670 v3
and 256 GiB ([Real hardware](real-hardware.md#newton-a-supermicro-x10dri-of-two-sockets)),
measured by `numabench` ([Loadable modules](modules.md#numabench)) --
each node's gigabyte, past either socket's 30 MiB of last-level cache, as
each node's CPUs reach it:

    numabench: 1024 MiB a node, 8000000 loads a pair, 2 nodes
      CPUs of    memory of       load ns    read GB/s    its pages
      node 0     node 0            137.6         8.16         100%
      node 0     node 1            193.2         6.37         100%
      node 1     node 0            193.3         6.81         100%
      node 1     node 1            137.9         8.67         100%

A line of the other socket's memory takes 55 ns more -- 193 against 138,
the TLB's misses in both -- and one CPU reads it at four fifths of the speed;
256 MiB a node says the same (130 and 182 ns). Before the kernel knew of
nodes every free page was on one list, in the order of their addresses,
node 0's first: a task on the second socket was given the first socket's
memory until it ran out, and paid the second and third rows for all of it.
The last column is the allocator checked: every page of each node's memory
its own node's, by its physical address.

## Where the topology comes from

`kernel/numa.{h,cpp}`, `kernel::Numa`. On x86-64 the ACPI parse
(`drivers/acpi.cpp`) reads two tables after the MADT:

- the **SRAT** (ACPI 6.5, 5.2.16): each CPU's proximity domain, by its
  local APIC id (16-byte entries; the domain's high three bytes from the
  table's revision 2 on) or its x2APIC id (24), and each range of memory's
  (40), enabled by bit 0 of their flags;
- the **SLIT** (5.2.17): a byte a pair of domains, the distance from one to
  the other -- 10 a domain's to itself.

`main2` seals what was said right after the parse, before the heap and
before a second CPU runs (`Numa::seal`); from then on it is read without a
lock, and nothing changes it. The domains are the nodes, in their order.
The machine is **one node** -- what the kernel was before it knew of nodes,
so that a wrong table costs speed and never correctness -- when the tables
name one domain or none, and when they do not hold together: a structure cut
short or of no length, an entry shorter than its fields, a CPU in two
domains, two domains' memory overlapping, more than `MAX_NODES` (16) domains
or `MAX_RANGES` (64) ranges. A SLIT whose diagonal is not 10, or with a
distance under 10, is set aside for 10 and 20. A CPU the SRAT does not place
is node 0's, and so is memory no range of it covers. arm64 boots from a
device tree, which says nothing of nodes here: one node.

The shell's `numa` command groups logical CPU numbers by node. This
historical capture from Newton used the old APIC numbering, booted with
`hugepages=16G`, half a minute after `boot: complete`, its free pages still
being zeroed:

    node 0 (domain 0): CPUs 0-11,16-27 (24)
      memory 0x0-0x80000000, 2048 MiB
      memory 0x100000000-0x2080000000, 129024 MiB
      free 120731 MiB, 8068 MiB of it zeroed; huge pool 8122 MiB, 8122 MiB of it free
    node 1 (domain 1): CPUs 32-43,48-59 (24)
      memory 0x2080000000-0x4080000000, 131072 MiB
      free 122808 MiB, 24259 MiB of it zeroed; huge pool 8262 MiB, 8262 MiB of it free
    distances:
            0    1
       0   10   21
       1   21   10

Haswell-EP numbers a socket's twelve cores 0–5 and 8–13, hence the gaps
in this capture. The kernel now assigns CPU 0 to the boot processor and
numbers the other CPUs consecutively in MADT order. It translates each
SRAT APIC ID to the same index before building the node's CPU set. Use
`lscpu` to see the mapping. The `numa` command shows the firmware's
topology, including CPUs parked by `maxcpus`.

## The page allocator

`mm/page_table.{h,cpp}`. Every free page is on its own node's two lists --
the pages as their last owner left them, and those known zero -- and nobody
else's (`PageTable::NodeFree`); the machine's counts are their sums.

- **Allocation** takes from the node of the CPU it runs on
  (`Numa::get_current_node`), then from each other node in the order of
  its distances, nearest first: it fails only where every node has none.
  `alloc_page_keeping_on` and `alloc_huge_frame_on` take a node -- a
  guest's memory, from the node its CPUs are placed on.
- **The free list is built before the tables are read**, so every page is
  node 0's until `seal`; `spread_free_pages` then moves each node's pages to
  its lists, a run at a time (`ListEntry::move_run_tail`) -- the list is in
  the order of the pages' addresses, and a node's pages are a few long runs.
- **The zeroing** (`PageZeroer`, [Paging](paging.md)) is a task a node, two
  on a machine of one, each on its node's CPUs zeroing its node's pages:
  their stores stay off the link between the sockets. The huge pool's
  blocks are zeroed by any of them, whatever node a block is on, the first
  task taking them first.
- **The huge pool** (`hugepages=`) is reserved after the spread, no longer
  with the free list: each node gives its share of the blocks -- as much as
  it has of the free pages (Newton's 16 GiB: 8122 MiB and 8262) -- and keeps
  its share of the pages kept free, its highest blocks first. A
  block is the node's its first page is; one no range covers is found past
  them all.
- `memusage` and `meminfo` end with a `node N:` line a node -- its free
  and zeroed pages, its huge pool, and in `meminfo` the RAM the firmware's
  map gives it -- and `memcheck` says each node's free and zeroed pages and
  checks that they add up to the machine's. On a machine of one node none
  of the three says anything of nodes.

What is not by node yet: `page_array_`, the descriptors, all on node 0; the
heap's shared lists of blocks kept for reuse (a few hundred KiB a size), and
a block a task freed after it moved; the IO-APIC's and MSI-X's interrupts,
which go where IRQ balancing puts them; the huge pool's zeroing; the page
tables, each taken where its mapping was made.

## TCP placement

On x86-64 the default `mlx5=auto` policy follows each host-owned
ConnectX-6 Lx function up the configured PCI bridges. It matches the
root bus against `_BBN` and a root port against `_ADR` in the firmware
DSDT. A port's `_PXM` takes precedence over its host bridge's. A matching
SRAT domain gives the dense node index. Different PCI functions may
share a root port. Their numbers say nothing about socket placement.

This is a bounded static reader for segment zero. It recognizes PCI
root devices with a leading integer PNP0A03/PNP0A08 ID, local integer
names, simple zero-argument returns and a matching system bus scope.
It does not evaluate arbitrary AML, run firmware methods or load SSDTs.
A missing or unusable hint falls back to the boot CPU's node. An explicit
`netnode=N` overrides all functions. Other PCI drivers keep their original
placement. Check `mlx5stat N` for `interface`, `pci_node` (discovered
hint), `rx_cq_node`, `rq_node`, `sq_node`, `poll_node` and per-lane
`rqN_local`. A value of -1 indicates an unavailable hint or no pinned
poller. The actual receive completion ring determines the stack's node.

The kernel scopes allocations to the port during probe. Where mlx5
functions span multiple nodes, it divides the common frame budget by
function count. Each additional node gets its own ring, with the largest
share serving as the default. CPU caches refill locally. A frame released
on another node goes home, and a local shortage can use remote spares.
The shell reports the total over all rings. Changing a profile cannot
migrate live DMA or create new hardware queues.

The TCP layer reserves up to sixteen 512 KiB windows per reported node,
with a budget of one window per 64 MiB free there. It requests fresh
16 KiB runs from the page allocator and checks each physical page
against the node. Ports on the same node share this reserve.
By default each direction of a bulk connection uses one entry.
`net tcp eth1 window=1024` and `window=2048` let new bulk buffers
combine two or four entries of that same node's reserve into one
logical ring. The unit is KiB. The global and per-node memory budgets
do not increase. A 2 MiB duplex connection can use eight entries,
leaving room for a second one on a node with all sixteen. Failed
reservations release any partial claim and try a smaller size. Heap
allocations retain their ordinary limits.

Choose the size before opening connections. The SYN exchange fixes
the receive scale and the actual buffer size is fixed when allocated.
A later change neither resizes a live ring nor renegotiates window
scaling. The peer must offer scaling to use the full advertised window.
`net tcp eth1` shows `window_kib`, allocations above 512 KiB by direction
(`wide_rx` and `wide_tx`), and smaller successful allocations after a
larger request (`wide_short`). `tcpstat rx` counts physical reserve
entries under `in_use`. Set `window=512` to restore the default.

Small connections
keep their embedded rings. An unknown device node, an exhausted reserve
or a failed allocation leaves the existing heap path available. The
connection table, send bookkeeping and application buffers retain their
usual placement.

After CPU bring-up, one data poller per mlx5 DMA node requests
network soft IRQs on an online CPU of that node. A remote pass skips
these devices once their local poller has started. The lane remains
serial across devices, including listeners sharing per-lane state. If
a worker cannot start, its parent keeps polling. Explicit transmission,
panic output and application CPU masks retain their existing behaviour.

`tcpstat rx` shows cumulative counters across all interfaces. Compare
two snapshots with no other workload if possible. Each connection lock
acquisition on input increments `locks`. `segments` counts packets passed
to the TCP state machine. `paired_ack` counts first segments whose ACK was
combined with the next. A gap or duplicate restores immediate ACKs
through the next 128 in-order segments. `rx_notify` counts groups
adding readable data.
For every 64th acquisition the wait including clock overhead contributes
to `wait_ns`. Divide its change by the change in `samples`. Of the samples
on known interfaces, `near` and `far` count those on the DMA node and
elsewhere. `read_samples`, `read_wait_ns` and `read_near` sample the
reader's acquisitions. `split_reads` counts copies outside the connection
lock. `hits` and `fallback` count acquisitions and misses of an enabled
reserve. Both controls start enabled. `tcpstat batch=off` disables grouping
and `tcpstat local=off` bypasses the reserve on subsequent allocations.
Use `batch=on` and `local=on` separately to restore the defaults.

### TCP receive coalescing

The two interfaces participating in NAT use ordinary per-packet dispatch.
A packet addressed to the host can still be a reply that NAT must forward
to a guest. Unrelated interfaces can group local TCP data and ACKs as
usual. For example, when guests use `hv0` and an uplink on `eth0`, a
private transfer between hosts on `eth1` can still use GRO. The receive
path reads the two device slots together for each candidate packet, so
a change of uplink takes effect on existing connections as well.

`net gro <nic>` shows one interface's cumulative GRO counters. The
default is `pair` on auto-tuned mlx5 and `off` elsewhere. With `tcpstat batch=on`, the device can hand up to
64 adjacent frames to TCP. The maximum combined payload of each run
is 65,495 bytes, allowing for IPv4 and TCP headers. The stack verifies
each segment before combining in-order payloads on an established
connection with no outstanding sends. It checks the advertised receive
edge, space, sequence, flags, ACK and peer window before writing into the
receive ring. Gaps, duplicates, pending FINs, options, quick ACKs,
recovery, invalid packets and per-packet tracing interrupt aggregation.
No unacknowledged run is kept between harvests.

When the entire run was copied into a local window, the first sequence
number of the next prefix supplies the ACK boundary. The last prefix
ends at the validated byte count. Each prefix still advances the ring
and its advertised window separately. The receive CPUs update their
own run counters. The shell sums them across CPUs and reports the
largest individual run in `gro_max`. Take snapshots with traffic
stopped for an exact comparison of several fields.

Use `net gro eth1 pair` to preserve an ACK every two segments while
submitting replies in one batch. The numeric modes are experiments for
isolated links. Their larger intervals can delay congestion feedback and
depart from the ACK frequency recommended in
[RFC 5681 section 4.2](https://www.rfc-editor.org/rfc/rfc5681#section-4.2).
A short run is acknowledged at its end. Offload on the peer is optional.
`tcpstat batch=off` bypasses grouping on every interface and retains
the configured GRO modes. Use `net gro eth1 off` to disable a mode.

With `net gro eth1 flows=on`, a harvest containing exactly two interleaved
streams of plain contiguous data can be partitioned before coalescing.
The partition preserves the order of bytes within each stream. A third
tuple, a bad packet, an option or control packet, a sequence gap or a
different advertised window in either stream leaves the whole harvest
in arrival order. Only the current harvest is considered. `gro_mixed`
counts partitions and `gro_flows` reports the switch. It starts disabled,
and is effective only with a nonzero interval. Use `net gro eth1 flows=off`
to reset the switch separately from the ACK interval.

With `net gro eth1 view=on`, a new bulk receive window reserves space
for up to 192 immutable frame references. For an eligible GRO run, TCP
can leave payload in those frames until the application reads it. Each
byte still occupies its usual logical ring position and consumes receive
credit. A reader can return short at the boundary between the two kinds
of storage. It releases whole frames outside the connection lock. A
short final fragment is copied under that lock. The cap for the whole
machine is one eighth of the frame pool. At either limit, on allocation
failure or for unpooled frames, TCP copies into the window as usual.
`view_bytes` counts bytes that skipped the first copy on this NIC.
`view_live_global` counts credits across all NICs, including those
in active reads. Each coalesced run reserves up to the number of free
slots needed and returns unused credits before dropping its connection
lock. A short grant allows the first packets to use views and leaves
the rest to ordinary copies. A reader returns the credits for whole
frames together after the copy. A partial frame keeps its credit.
An idle snapshot therefore shows exactly the outstanding views. `view=off` stops taking new references and leaves
outstanding reads intact. This switch starts disabled.

`net gro eth1 gather=on` groups the copies in each verified GRO run
going to a NUMA-local bulk receive window. The writer copies packet
payloads into their final ring positions under one lock per touched
16 KiB part. At a part or ring boundary it drops the old guard before
acquiring another. The connection stays locked. Its tail advances only
as each prefix is acknowledged, so the ACK sequence and the advertised
window still reflect that prefix. No part lock is held when making an ACK.
There is no intermediate buffer.

Automatic mlx5 tuning enables gathered copies. Small and heap windows keep the ordinary
copy path. With `view=on` the view path takes precedence for the whole
run, including any copies at the limit for held frames. `gather_bytes`
counts only bytes actually copied by the grouped writer. `gro_write_locks`
counts local part locks for GRO writes on either copy path, excluding
readers, ordinary TCP segments and the connection lock. Compare counter
deltas for equal payload sizes. Use `net gro eth1 gather=off` to restore
the ordinary path independently of the ACK interval.

### Sender ACK processing

`net tcp eth1 fast=on` lets an established SACK sender retire two or
more original segments with one update of the send ring. The ACK must
advance exactly to a segment boundary. The prefix must have increasing
send order, no retransmissions and no holes. At one observation time
the last original gives the shortest RTT of that prefix. RACK sees that
sample once. A partial ACK, an outstanding probe, a SACK block or active
recovery keeps the ordinary segment walk. `ack_runs` counts successful
prefixes and `ack_records` counts their segments.

`net tcp eth1 batch=on` allows up to 32 adjacent plain advancing ACKs
of one established flow under one lock in a large GRO harvest. Each ACK
retains its own validation, window update, congestion control and timers.
`ack_groups` and `ack_grouped` count only groups larger than eight and
the ACKs in those groups. Without GRO the harvest is limited to eight.
Automatic mlx5 tuning enables ACK batching. Fast retirement remains off.

`net tcp eth1` reports per-interface TCP checksum failures. The four
categories use the unverified header for diagnostics only. A malformed
header length counts as `bad_other`. SYN, FIN and RST take priority over
payload, followed by data, empty ACKs and other packets. Their sum is
`tcp_bad_sum`. `verify=on` additionally checks each TCP segment that
would have relied on a hardware indication. A mismatch is dropped and
counts in both `hw_mismatch` and `tcp_bad_sum`. `hw_checked` counts
these audits. Leave `verify=off` for throughput tests.

### ACK latency at the sender

Use `net tcp eth1 timing=on` on the data sender, take a snapshot with
`net tcp eth1 timing` before and after the transfer and finish with
`net tcp eth1 timing=off`. The default is off. All counters are cumulative.
`probes`, `dsacks` and `timeouts` count TCP events on this interface even
when timing is disabled. Collect snapshots while the traffic is idle.
The clock reads and accounting under the TCP lock can affect the result.

mlx5 timestamps short completions with the host boot clock after checking
the ownership bit and the completion. TCP times pure ACKs with this stamp
on both the individual and grouped receive paths. Each ACK in a group
gets its own sample. `enter_us` runs from observation to the start of
TCP handling under the connection lock, `done_us` through its end.
These intervals include time spent on earlier packets in a batch.
They exclude time before the driver saw the completion. A third
histogram, `upper_us`, starts at a conservative lower bound on the last
empty check of that RX queue and ends after processing. It bounds the
time since the completion became visible in memory. It does not measure
arrival at the physical port. Samples without a recent empty observation
(roughly 4 ms) have no upper bound and skip that histogram.

`probe_done_us` restricts `done_us` to the first timed ACK advancing
SND.UNA with a tail loss probe pending. `seen_before` means the driver
had observed this ACK before TCP decided to probe. `empty_after` means
the same queue still tested empty after that decision and before this
ACK. `uncertain` counts the remaining cases, including ties at microsecond
resolution. `probe_lag_us` measures the time from the decision to the
observation for the latter two cases. Compare the classified count with
`probes` to check coverage. Other traffic, ACKs carried with data and
probes cleared without an advancing ACK can leave gaps.

Each row contains 13 counts for whole microseconds, starting at 0, 1,
2, 4, 8 and successive powers of two through 2048. The last bin is open.
The driver packs the low 22 bits of microseconds into the frame header.
The packet must reach TCP within 2.097 s. `invalid` counts detected
clock reversals and ambiguous ages. A stall spanning the full 4.194 s
wrap can alias a short delay.

### Receive frame recycling

`net gro eth1 recycle=on` enables a separate cache per mlx5 receive
queue. The poller and a TCP reader can run on different cores, each
with its own frame pool cache. Returning a consumed frame to its original
queue lets that queue post a replacement without first going through
both CPU caches and the shared pool ring. The mode applies to batched
local TCP, with or without GRO and with or without `view`. The last owner
checks the pooled frame has a single reference. A buffer still in use
cannot be reposted. The device resets length, writable room and checksum
metadata before handing the frame to the driver. DMA completion and
descriptor ordering are unchanged.

The device reserves space for up to 192 frames per lane, with a combined
limit of one eighth of the frame pool across devices. The limit for
outstanding TCP views is independent. A full cache falls back to ordinary
frame release. `rx_saved` counts cached frames, included in `netpool`'s
in-flight count. `rx_reused` counts replacements taken from the cache,
`rx_fallback` the rest of the slots requested by the driver while enabled.
`net gro eth1 recycle=off` drains all lanes and frees the tables. The
ordinary `net gro eth1 off` changes only the ACK interval.

Compare deltas of `gro_runs`, `gro_segments`, `gro_bytes` and `gro_acks`
(replies built inside these runs). `gro_max` is the largest payload
seen since boot. `paired_ack` in `tcpstat rx` counts only the original
eight-frame path. Compare actual reverse packet and doorbell counts
at the interface, including ordinary ACKs outside coalesced runs.

### TCP transmit queues

`net tx eth1 balance=on` distributes new active and passive opens over
the enabled TX queues in round-robin order. Enable TX spreading first
(`mlx5stat 1 txq=on` on a four-queue mlx5 interface). The assignment
is independent on each host. The SYN, data, ACKs and retransmissions
of a connection use the same local assignment. Application backpressure
checks that queue too. The `bindings` counter counts assignments. Changing
`balance` affects subsequent opens. Disabling TX spreading forces all
traffic through queue zero. Change spreading only on an idle link.
Automatic mlx5 tuning enables balancing when TX spreading is active.
Other interfaces retain the ordinary tuple hash. UDP and receive steering
are independent of this switch.

### Publishing application writes

`net tx eth1 unlock=move` transfers a complete application batch to an
empty transmit lane in one queue move. The sender builds each batch
under one connection lock. All segments share an IPv4 destination and
tuple, so the first header selects the lane for the entire batch.
`unlock=early` also releases the connection lock just after the move.
The lane lock remains held through the driver flush. The next writer
can build its frames but cannot pass an already published batch.

The default `unlock=off` keeps ordinary queue admission. A busy lane,
an invalid destination, disabled interrupts and panic output retain
the ordinary path. Only the application's new TCP data takes the
shortcut. ACKs, retransmissions and mixed batches use normal admission.
`net tx eth1` shows `unlock` (0 off, 1 move, 2 early) and counts batches
under `moved`, `early` and `fallback` since device creation. The counters
are independent of timing probes.

`net tx eth1 limit=8` or `limit=16` reduces the maximum number of
frames in each application send critical section. `limit=32` restores
the default. A shorter write flushes on return in every mode. A call
samples the limit once, before it queues any segments.

### Following a TCP receiver

Each connection records the logical CPU that handled its handshake and
samples again after 64 accepted input groups. The sample belongs to the
connection generation. A different connection can use the same slot
without inheriting it. The CPU processing TCP can differ from the CPU
polling a port and from the node holding the NIC's DMA pages.

A caller with a dedicated worker can pass the sample when starting it.

```rust
let task = kcore::task::spawn_near_with("reader", stream.rx_cpu(), stream, read_stream);
```

`TcpStream::numa_node()` reports the sampled CPU's node. Both queries
return `None` without a sample. `TcpStream::preferred_cpus()` returns
the other cores sharing its L3 and node, falling back to other cores of
the node, then the node itself. An unknown source gives an empty set.
This is a description of locality. The scheduler also considers load and
the task's allowed CPUs. The worker takes its hint once, as it starts.
Reading a stream leaves the current task's policy alone, including
when one task handles streams on different nodes.

The SSH session, API connection and inbound ipcnet link workers use
this hint. An outbound ipcnet link starts before it connects, so it has
no sample at spawn time. The listener and an SSH session's separate
command tasks keep their own policies. To measure placement on both
ends, use `tlsbench` in network mode with `cpu=auto`, then repeat with
`cpu=any` for an ordinary worker or `cpu=caller` for the calling task.

When extra queues are available the pollers prefer separate L3 groups
on their node. A single set handles all ports there, covering the union
of RX and TX lanes, including final completions after senders stop.

### Idle polling on ConnectX-6 Lx

Each mlx5 function uses entry zero of its MSI-X table for its event queue
(EQ). The interrupt wakes the function's control task. The task drains
the EQ, identifies the receive completion queue (CQ) and wakes the
corresponding RX/TX worker on its DMA node. Firmware page requests and
link changes stay on the control task. The CPU taking MSI-X can be on
another node without moving packet processing there.

While frames are moving, workers poll every 125 µs and a receive burst
can request another pass immediately. After 16 quiet samples with no
outstanding sends, a worker requests one last pass and sleeps. The RX
owner arms its empty CQ for the next completion and checks for a packet
again. A send wakes a parked worker so it can retire the last TX descriptor
even if the peer never replies. A 10 ms timeout covers a missed wakeup.
If MSI-X setup fails, the affected lanes keep polling.

`mlx5stat 0` shows the function's policy (`irq`), its vector, interrupts,
arms and completion events. `parked` is a bit mask of the node's idle
workers for this port. `idle_waits` counts entries into timed waits.
These last two reflect shared workers. Avoid adding their counts across
ports. To compare with continuous polling on a node, run
`mlx5stat 0 irq=off` on a port with all the shared lanes. Restore the
automatic behavior with `mlx5stat 0 irq=on`. The control EQ still handles
firmware events and any outstanding notifications during the comparison.

### TCP retransmission storage

`net tcp eth1 save=copy` is the default. The sender saves the first
segment of a hardware group in the byte ring, then saves the remaining
payload that actually got frames. `save=group` instead copies the whole
accepted prefix into the ring in one operation after frame construction.
Both retain the usual per-segment tracking and ACK handling.

`save=share` can keep an immutable reference to each pooled frame of
a hardware TCP group. The driver owns the original and may read it
until completion. TCP can independently release its reference when
the whole segment is cumulatively acknowledged or the connection is
discarded. A partial ACK leaves the remainder available. Replays always
build fresh frames, reading both the saved ranges and ordinary ring
bytes in stream order. The same window credit is consumed in every mode.

`save=reuse` additionally keeps up to 128 cumulatively acknowledged
references per bulk window within the same reservation. A new group
can take each buffer back only after the driver released its last
reference following DMA completion. A busy frame is skipped without
waiting. `save_reused` counts frame allocations served this way.
Remaining spares drop with the window. Switching off reuse clears
them on the next advancing ACK or when the window is released.

Select sharing or reuse before allocating a bulk send buffer. It reserves up to
512 frame references per connection, subject to a global limit of one
eighth of the frame pool. The reservation is released with the window.
A missing reservation, descriptor pressure or a non-pooled frame uses
the byte ring. Changing mode leaves outstanding data valid. Drivers
without hardware groups and small or ungrouped sends retain copies.

`net tcp eth1` reports `save` (0 copy, 1 group, 2 share, 3 reuse), bytes saved by
each experimental path (`save_group_bytes`, `save_shared_bytes`), bytes
copied on sharing fallback (`save_fallback_bytes`), and bytes read from
held frames for recovery (`save_replay_bytes`). `save_reserved_global`
is the system-wide descriptor budget currently reserved by connections.
It counts slots, including unused ones. Check it after closing the tests.

### Transmit timings

`tcpstat tx=on` enables per-CPU counters and times one call in 64 for
each probe. `tcpstat tx` reads them and `tcpstat tx=off` stops sampling.
Take differences between snapshots with as little other traffic as
possible. Divide the change in each time by the change in samples
for that probe. Times include reading the clock and any preemption.

- `send_wait_ns` measures acquiring the connection lock in TCP send.
  Compare this to `tcpstat rx` for input and reader wait times.
- `send_work_ns` times the same sampled acquisitions through the last
  operation under the connection lock. `send_items` counts frames in
  the sampled batches, including zero for an empty batch.
- `acklock_wait_ns` and `acklock_work_ns` cover input groups starting
  with a payload-free ACK. `acklock_items` counts frames in the sampled
  groups. Later frames in a group can include data.
- `window_work_ns`, `buffer_work_ns` and `credit_work_ns` sample waits
  outside the lock. The reasons are the advertised receive window, a
  full send buffer, and the remaining send limits (congestion credit,
  recovery or segment table capacity), respectively. A zero sample
  count gives no duration estimate.
- `build_work_ns` covers saving new data for retransmission and building
  its initial frame. `build_items` counts bytes in sampled calls.
- `build_frame_ns` is the portion of those same sampled calls spent
  building frames, including frame allocation and copying. Subtract
  it from `build_work_ns` to estimate the remaining work, including
  preserving the retransmission data and reading the clock. Divide
  by `build_items` for time per byte.
- `queue_wait_ns` measures acquiring a transmit lane's lock.
  `queue_work_ns` includes queueing and flushing to the driver.
  `queue_items` counts frames enqueued in sampled runs. This probe
  covers device submissions for all protocols, including TCP ACKs.
  Completions serviced asynchronously by pollers are outside this time.

## The scheduler

`Task::select_next_task_queue` (`kernel/task.cpp`, [Scheduler](scheduler.md)):
a task moves to a lighter queue of its own node -- its queue's CPU's -- for a
difference of `MIGRATE_THRESHOLD` (2), and to another node's for one more
(`NUMA_MIGRATE_EXTRA`): there it leaves its memory behind. A task placed for
the first time goes to its creator's node's lightest queue unless another
node has a lighter one. On a machine of one node every queue is the node's,
and this is the rule it always was.

## Guests

`hv` ([The hypervisor](hypervisor.md)) places a guest's vCPUs as before --
whole cores, sharing the first's last-level cache where they can, which on
a part without cluster-on-die is its socket -- and takes its memory from the
first vCPU's node. Or a guest names its node: `node=N` to `hv start` and
`hv create`, `node = N` in its vm.toml, `node` to the vm provider's
`create`. Its vCPUs and the task that serves its disks are then placed on
that node's CPUs alone (`Cores::take` narrows the CPUs the placement may
take to the node's), and its memory is the node's. A node the machine does
not have is refused as the guest is read (`node=2: this machine has 2 NUMA
nodes`), a `cpu=` of another node as it is placed (`cpu 5 is node 0's, not
node 1's`), and a node too busy for it with the placement's own reason,
`(on node 1, as asked)` after it. Either way `Spec::placed` sets the node
its memory comes from, `LinuxGuest::new_on` hands it
to `GuestMemory::place_on`, and `Run::new_on` / `Run::new_huge_on`
(`kcore::frame`) take every frame or block of the pool from it, the nearest
node's when it has none. `hv start`'s line ends with which node, and how
much of the memory was found there by the pages' physical addresses
(`GuestMemory::pages_on`): `..., its memory node 1's (100%)`; `hv list` and
the vm provider (`node`, `node_memory_pct`) say the same while it runs, and
`hv vms` the node a vm.toml asks for. A machine of one node builds guests as
it did, and its line says nothing of nodes.

## In the management panel

The `system` provider's `numa` read ([The management bus](mgmt.md)) is each
node: its CPUs, the RAM the firmware gives it, what of it is free and zeroed,
its share of the huge pool, its distances. The panel draws it as a table on
the host's system page, from the descriptor as it draws every resource; its
form for a new VM offers the host's nodes where it has more than one, each
with its CPUs and what it has free for a guest (the huge pool's free blocks
where there is a pool, else its free pages), and a VM's page says its node
and how much of its memory is there.

## From Rust

`kcore::numa`: `node_count`, `cpu_node`, `node_cpus`, `distance`,
`phys_node`, `node_free_pages`; `kcore::frame::{Frame, HugeFrame}::new_on`
and `Run::{new_on, new_huge_on}`. Values only across the C ABI
(`ffi::numa`, `kernel_frame_alloc_on`, `kernel_frame_alloc_huge_on`): a CPU
or a node past the machine's is answered for, and a node to allocate on that
is not there is the calling CPU's.

## Tests

- every boot: `test_numa` -- the nodes' counts add up, a page the kernel takes
  is its CPU's node's while that node has one free, a page taken for a node
  is that node's, and each goes back to its own lists;
- `SMOKE_NUMA=1 tests/smoke-test.sh` (in CI): QEMU's two nodes, 2 CPUs and
  512 MiB each, 21 apart -- the tables read, the pages spread, `test_numa`;
- `cpp-fuzz.py --target acpi`: SRATs and SLITs, random, damaged and the
  X10DRi's, against a judge of the target's own for what `Numa` makes of
  them; `--target pagetable`: machines of two or three domains -- in no
  order, far apart, one of CPUs alone, a range of none, a SLIT that holds or
  does not -- every free page on its own node's lists, an allocation the
  nearest node's head, the pool each node's top first and
  `alloc_huge_frame` the nearest node's first choice;
- on the metal: Newton, the X10DRi -- `numa`, `memcheck` and `numabench`
  ([Real hardware](real-hardware.md#newton-a-supermicro-x10dri-of-two-sockets)).
