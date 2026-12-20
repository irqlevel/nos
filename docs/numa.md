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

On x86-64, `netnode=N` selects the preferred node for the initial network
frame pool and physical NIC probe. Use the node the PCI device is attached
to. The default is the boot CPU's node. All physical NICs share this boot
preference. A driver can report the actual node of its receive DMA at
registration. For mlx5 this is the node of the receive completion ring
shown by `mlx5stat`. This does not discover a PCI root bridge's proximity
domain. A local completion ring still depends on selecting the right
boot node.

The TCP layer reserves up to sixteen 512 KiB windows per reported node,
with a budget of one window per 64 MiB free there. It requests fresh
16 KiB runs from the page allocator and checks each physical page
against the node. Ports on the same node share this reserve.
Bulk connections can use one window for each direction. Small connections
keep their embedded rings. An unknown device node, an exhausted reserve
or a failed allocation leaves the existing heap path available. The
connection table, send bookkeeping and application buffers retain their
usual placement.

If all mlx5 receive completion rings share a node, the common poller
tries to run on the online CPUs of that node once scheduling has started.
If there is no suitable CPU or the worker cannot be started, the original
poller continues. This affects the CPU requesting a soft IRQ. Other
devices, the timer and callers can also request one. The application
keeps its own CPU mask.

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

`net gro <nic>` shows one interface's cumulative GRO counters. The
default is `off`. With `tcpstat batch=on`, the device can hand up to
64 adjacent frames to TCP. The maximum combined payload of each run
is 65,495 bytes, allowing for IPv4 and TCP headers. The stack verifies
each segment before combining in-order payloads on an established
connection with no outstanding sends. It checks the advertised receive
edge, space, sequence, flags, ACK and peer window before writing into the
receive ring. Gaps, duplicates, pending FINs, options, quick ACKs,
recovery, invalid packets and per-packet tracing interrupt aggregation.
No unacknowledged run is kept between harvests.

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

Compare deltas of `gro_runs`, `gro_segments`, `gro_bytes` and `gro_acks`
(replies built inside these runs). `gro_max` is the largest payload
seen since boot. `paired_ack` in `tcpstat rx` counts only the original
eight-frame path. Compare actual reverse packet and doorbell counts
at the interface, including ordinary ACKs outside coalesced runs.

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

With `mlx5rss=N`, the three extra receive workers prefer separate L3
groups on the completion ring's node. The common poller covers lanes
whose worker could not start. By default all receive queues on a port share one send queue. With
`mlx5tx=N` the extra pollers also reap the corresponding send rings,
including the last completion after senders stop.

### Transmit timings

`tcpstat tx=on` enables per-CPU counters and times one call in 64 for
each probe. `tcpstat tx` reads them and `tcpstat tx=off` stops sampling.
Take differences between snapshots with as little other traffic as
possible. Divide the change in each time by the change in samples
for that probe. Times include reading the clock and any preemption.

- `send_wait_ns` measures acquiring the connection lock in TCP send.
  Compare this to `tcpstat rx` for input and reader wait times.
- `build_work_ns` covers saving new data for retransmission and building
  its initial frame. `build_items` counts bytes in sampled calls.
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
