# ConnectX-6 Lx on two EPYC hosts

## Idle RX and the VM workload, 2026-12-22

Both servers ran the same kernel with MSI-X support and 112 Alpine Linux
guests per host. Each guest used two threads of a dedicated core and 4 GiB
of local huge pages. The test switched the shared workers on the NIC's node
between periodic polling (`mlx5stat 1 irq=off`) and [adaptive polling](../docs/numa.md#idle-polling-on-connectx-6-lx)
(`mlx5stat 1 irq=on`). Both functions on these hosts share a node and have
four lanes. No guest was running a benchmark during these measurements.

Each sample spans five 10-second `cpufreq` windows. The figures below
are milliseconds of scheduled CPU time per second from `ps` snapshots
around those windows (about 55 seconds total), summed across the host.
They include all softirq workers. They exclude short-lived SSH command
tasks and time the kernel charges to idle threads. Hardware busy time
has a different denominator and the shell truncates it to 0.1 percentage
points on each logical CPU. The 256-entry `top` snapshot misses tasks.

| Host and mode | mlx5 | softirq | vCPUs | All non-idle tasks | mlx5 switches/s |
|---|---:|---:|---:|---:|---:|
| A, periodic | 85.34 | 181.24 | 150.18 | 418.82 | 31,332 |
| A, adaptive | 2.27 | 3.05 | 150.68 | 158.07 | 613 |
| B, periodic | 85.54 | 180.85 | 150.44 | 418.89 | 31,328 |
| B, adaptive | 2.25 | 2.98 | 151.04 | 158.33 | 601 |

Five spaced pings to each private port added five interrupts. A separate
five-second UDP run at 20,000 packets/s in each direction delivered all
100,000 datagrams per direction with two interrupts on each receiver.
The pool returned to 32,768 frames in flight across the two four-queue
ports on each host. Neither host reported lost frames.

For TCP, each host sent four 8 GiB streams over eth1 to the other host,
once per mode. The receiver verified the contents and the sender received
confirmation. A separate four-stream test checked an offset-dependent
pattern. Rates use the receiver's first start through its last completion.

| Direction | Periodic (Gbit/s) | Adaptive (Gbit/s) |
|---|---:|---:|
| A to B | 8.80 | 8.94 |
| B to A | 8.95 | 8.84 |

## TCP grouping with the guest switch active, 2026-12-22

The virtual switch enabled NAT from hv0 to eth0. At `ab123c42`,
`Device::local_tcp` consulted a global NAT flag, which also ruled out
grouping on eth1. Both hosts reported `gro=2` and `ack_batch=1` on
eth1, but their `gro_runs` and `ack_groups` stayed at zero. `ack_runs`
is a separate counter for fast retirement, which was off throughout.

The fix publishes the two NAT device slots together. Local traffic on a
third interface stays eligible for TCP grouping. During the rolling
update we kept 112 guests running on each host for both directions of
the test, with only host A updated. Each transfer used four connections
carrying 2 GiB apiece on eth1.

| Direction | Receiver GRO runs | Sender ACK groups | Gbit/s |
|---|---:|---:|---:|
| A to B | 0 | 236,853 | 8.83 |
| B to A | 294,354 | 0 | 23.59 |

When A received the data, GRO covered 8,586,213,800 of 8,589,934,592
bytes. With only the sender updated, ACK grouping alone left the rate
near the starting point.

With both hosts updated, all 224 guests still running, and NAT active in
both directions between hv0 and eth0, we repeated the private eth1 test.
The two earlier adaptive runs used the same guest count, four connections,
8 GiB per connection and the same defaults (`gro=2`, `ack_batch=1`,
`ack_fast=0`, `cpu=auto`, RSS by tuple). No tuning between tests.

| Direction | Before, Gbit/s | After, Gbit/s |
|---|---:|---:|
| A to B | 8.937 | 23.645, 23.630 |
| B to A | 8.844 | 23.646, 23.645 |

The mean rose from 8.89 to 23.64 Gbit/s. GRO covered 99.954% of 128 GiB.
All four transfers passed receiver verification and sender confirmation,
with no new checksum failures, RX rejections, hardware errors or discards.
Separate 256 MiB transfers checked the offset-dependent pattern each way.
These are host TCP measurements. Guests were idle.

We also sent ICMP through NAT from one guest per server to the other
host's public interface. One first packet encountered an empty gateway
ARP entry (`no next hop` increased by one). With the gateway resolved,
all six probes in each direction got replies and created NAT mappings.
The 23.6 Gbit/s measurements from 21 December below used a different
configuration.

## Where to look next

**Start at the data receiver.** With receive views enabled, a pure ACK
rarely sat in the sender's TCP input path when TCP decided to send a
tail loss probe (TLP). The effect followed the receiver when we switched
one end at a time. We still need to distinguish late data, late ACK
generation, time in the transmit queue and the return trip.

The [hardware](../docs/real-hardware.md#yandex-y4n-with-two-epyc-7713-processors),
[placement and receive controls](../docs/numa.md#tcp-placement) and
[ACK timing counters](../docs/numa.md#ack-latency-at-the-sender) describe
the tested configuration. The general recovery work is in [tcp.md](tcp.md).

## Measured baseline, 2026-12-21

Use `e0142ec5` for reproducing the measurements. The kernel built from
that tree before commit reported `2e90ef8b-ack1`. The earlier series used
`2e90ef8b` (`97238a2f-tlp1`). The intervening change adds diagnostics.
The tested changes leading up to it include per-CPU GRO statistics
and prefix handling (`424a9238`), batched view credit accounting
(`97238a2f`) and rounding the absolute TLP deadline up once (`2e90ef8b`).

Two hosts, each with two EPYC 7713s, 256 logical CPUs, 512 GiB of RAM
and a ConnectX-6 Lx. Use the private 25 Gbit/s port, MTU 1500, and leave
the management port alone. In the table, TX sends data and RX sends ACKs.
Each row combines four verified 96 GiB transfers, two per direction.
Speeds and CPU costs are medians. Event counts are sums on the test NIC.

| TX view | RX view | Gbit/s | CPU s/GiB, both hosts | TLP | D-SACK | ACK seen before probe | Empty CQ after decision | Uncertain |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| off | off | 23.632 | 1.555 | 18 | 18 | 1 | 14 | 3 |
| on | on | 23.641 | 1.486 | 477 | 477 | 1 | 396 | 80 |
| on | off | 23.636 | 1.574 | 14 | 14 | 0 | 9 | 5 |
| off | on | 23.589 | 1.513 | 339 | 339 | 0 | 283 | 56 |

- In the two symmetric cases we measured 51,285,797 pure ACKs. From
  observing the completion to returning from TCP handling, p50 fell in
  4–7 µs and p99 in 8–15 µs in both modes. All conservative upper bounds
  from the previous empty check were below 256 µs. A CQ check bounds
  visibility in host memory. Physical arrival at the port is unknown.
- The asymmetric case with RX views showed a separate tail on 1 → 2.
  There were 112 and 23 ACKs in the 128–255 µs bucket on the two runs.
  None was the first advancing ACK after a TLP. Retain the slow runs.
- With timing disabled on the new kernel, two 96 GiB runs per mode gave
  16 probes with both views off and 203 with both on. Across all 21 runs
  on this kernel both private interfaces reported zero TCP timeouts,
  checksum failures and hardware discards. Host totals include SSH.
- The 512 GiB soak with both views enabled took 185.983 s at 23.648 Gbit/s.
  Three 20 s windows cost 1.496, 1.523 and 1.507 CPU s/GiB. Of 431 probes,
  349 had a subsequent empty check and 82 were ambiguous. We counted
  431 D-SACKs. Equal totals alone cannot match individual duplicates.

### Earlier Ubuntu comparison

The `win1` kernel and Ubuntu 26.04.1 ran the same verified TCP workload
in separate boots on the same pair. Medians of four runs per row and OS.
Each host used local CPU 64 for the queue and 65 for the application in
the pinned case. The four-flow nos case used `gro=pair`. The ACK study
above uses `gro=16` and a later kernel. Keep these series separate.

| Connections and placement | nos Gbit/s | Ubuntu Gbit/s | nos CPU s/GiB | Ubuntu CPU s/GiB |
|---|---:|---:|---:|---:|
| 1, pinned | 22.54 | 17.08 | 1.029 | 1.138 |
| 1, automatic | 20.81 | 20.55 | 1.264 | 0.965 |
| 2, one queue | 18.94 | 23.22 | 1.456 | 1.124 |
| 4, RSS | 23.64 | 23.50 | 1.914 | 1.167 |

CPU cost sums OS-reported busy time per GiB at both ends. The operating
systems account for idle and interrupt time differently. In one Ubuntu
RSS run the four flows occupied three RX queues. Repeat the two-flow case
and automatic single-flow placement on the current tree.

## 1. Time data reception through ACK generation

- [ ] Add opt-in per-lane measurements from mlx5 RX completion to TCP
  lock acquisition, then to each `ack_prefix` and `submit_segments` in
  [gro.rs](../src/crates/layers/net/src/tcp/gro.rs). Cover short runs and
  the ordinary TCP path. Match an ACK to the last byte it covers, even
  when several prefixes share a batch. Preserve single-frame coverage.
- [ ] Split the tail by connection, lane, NUMA node and CPU. Record free
  receive window, reader lock time, held views and credit fallback around
  slow samples. Separate pauses before the first completion from work
  after it. Use both the empty-queue bound and the observation time.
- [ ] Report counts, p50/p99/p99.9 and absolute counts above 128 µs,
  512 µs and 2 ms. Count missed and ambiguous samples. Compare timing
  off and on without enabling per-packet tracing that bypasses GRO.

## 2. Follow the ACK out of the receiver

- [ ] Measure the wait from TCP handoff to `Tx::flush` in
  [send.rs](../src/crates/drivers/net/mlx5/src/eth/send.rs) and then to
  the SQ doorbell. Track queue occupancy, stalls and batch size. A
  doorbell means work was published. It gives no wire timestamp.
- [ ] Correlate bounded samples by connection generation, direction and
  sequence range, handling wrap, duplicate ACKs, retransmits and SACK.
  Use durations from a single host clock. A measured clock calibration
  would be needed for cross-host one-way times.
- [ ] If the receipt and reply stages are short, check the original
  data sender's submission delay and receiver poll gaps before changing
  the TCP recovery policy.

## 3. Test one change at a time

- [ ] If held frames or reader contention dominate, compare smaller
  credit batches and earlier release after reads. Check partial reads,
  ring wrap, exhausted pools and disconnects with references outstanding.
- [ ] If ACK submission dominates, try flushing a pending ACK batch at
  the end of the receive pass. Measure extra doorbells, fairness to bulk
  writes and CPU cost. Keep per-flow ordering and window updates intact.
- [ ] If an idle lane misses bursts, compare a short adaptive repoll
  against the current 125 µs poll interval. Measure idle CPU as well as
  throughput. Keep experimental controls off by default.
- [ ] Revisit one and two flows on one queue separately. An earlier
  two-flow run measured 18.94 Gbit/s on nos and 23.22 on Ubuntu.
  Re-run the same verified workload on both systems before claiming
  a single-queue or CPU efficiency improvement.

## Reproduction and acceptance

1. On these two boxes the private port is function 1, `eth1`. Check
   the mapping with `mlx5stat` before selecting it on another host.
   Boot with `maxcpus=256 x2apic=on hugepages=400G netnode=1 netframes=32768
   mlx5rss=1 mlx5tx=1 mlx5rx=1`. Wait for boot work to settle. Use four
   RX and TX queues, `depth=4096`, `rss=service`, `txq=on`, `csum=both`,
   `tso=bulk`, TX `balance=on`, TCP `batch=on`, 512 KiB window, GRO 16,
   `gather=on` and `recycle=on`. The numeric ACK interval is for this
   isolated experiment. Preserve the normal defaults.
2. Run `tlsbench raw oneway mb=24576 listen nic=eth1 port=39244 cpu=auto streams=4`
   on the receiver. Replace `listen` with `connect=<receiver-ip>` on
   the sender. Each flow sends 24 GiB in 16 KiB writes. For the soak
   use `mb=131072`. Require receiver verification and sender confirmation.
3. Alternate directions and switch `net gro eth1 view=on` and `view=off`
   independently. On the data sender enable `net tcp eth1 timing=on`,
   difference idle snapshots of `net tcp eth1 timing` around the transfer,
   then restore `timing=off`. Repeat with diagnostics disabled. Check
   link counters, all four RQs, pool balance, view credits and CPU affinity.
4. Calculate goodput from first send to final confirmation on the sender.
   Divide active CPU seconds by local progress in the same 20 s window
   on each host, then sum both ratios. Use the 256 MiB progress marks
   for interpolation. Compare TLP per GiB and per direction alongside
   CPU and goodput. Keep the 512 GiB soak and real loss tests.
5. Accept a change if the tail and probe rate improve in both directions
   beyond run-to-run variation, at comparable throughput and CPU cost.
   Require verified data, no new queue or pool losses and prompt recovery
   with a deliberately missing tail. Do not mask the problem by extending
   the timer. Run `make check`, `tests/mlx5-test.py`, `tests/net-fuzz.py`,
   smoke and network tlsbench on both architectures, ARM64 TCP, netload,
   netconsole and `tests/tcp-loss-bench.py --only tail --mb 1 --runs 3`.

## Run log

Each entry is one checked transfer in execution order. `base` has only
host-wide sender TLP totals. `idle` has timing disabled under load.
`timed` and `cross` use symmetric and asymmetric view settings,
respectively. `long` is the soak with its middle CPU window. The two
digits in the view column are TX/RX, with 1 for on. A dash means the
classification was unavailable. Zeroes on `idle` mean it was disabled.

| Series | Direction | View | GiB | Gbit/s | CPU s/GiB | TLP | Seen | Empty | Uncertain |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| base | 1 → 2 | 0/0 | 96 | 23.641 | 1.562 | 15 | – | – | – |
| base | 1 → 2 | 1/1 | 96 | 23.557 | 1.542 | 139 | – | – | – |
| base | 2 → 1 | 1/1 | 96 | 23.603 | 1.509 | 140 | – | – | – |
| base | 2 → 1 | 0/0 | 96 | 23.641 | 1.510 | 14 | – | – | – |
| base | 2 → 1 | 0/0 | 96 | 23.641 | 1.487 | 19 | – | – | – |
| base | 2 → 1 | 1/1 | 96 | 23.645 | 1.485 | 142 | – | – | – |
| base | 1 → 2 | 1/1 | 96 | 23.645 | 1.531 | 137 | – | – | – |
| base | 1 → 2 | 0/0 | 96 | 23.642 | 1.587 | 13 | – | – | – |
| timed | 1 → 2 | 0/0 | 96 | 23.631 | 1.553 | 9 | 1 | 7 | 1 |
| timed | 1 → 2 | 1/1 | 96 | 23.646 | 1.511 | 79 | 0 | 64 | 15 |
| timed | 2 → 1 | 1/1 | 96 | 23.641 | 1.485 | 154 | 1 | 136 | 17 |
| timed | 2 → 1 | 0/0 | 96 | 23.633 | 1.557 | 4 | 0 | 2 | 2 |
| idle | 1 → 2 | 0/0 | 96 | 23.625 | 1.567 | 5 | 0 | 0 | 0 |
| idle | 1 → 2 | 1/1 | 96 | 23.644 | 1.478 | 148 | 0 | 0 | 0 |
| idle | 2 → 1 | 1/1 | 96 | 23.631 | 1.469 | 55 | 0 | 0 | 0 |
| idle | 2 → 1 | 0/0 | 96 | 23.636 | 1.552 | 11 | 0 | 0 | 0 |
| timed | 2 → 1 | 0/0 | 96 | 23.617 | 1.622 | 4 | 0 | 4 | 0 |
| timed | 2 → 1 | 1/1 | 96 | 23.637 | 1.485 | 161 | 0 | 132 | 29 |
| timed | 1 → 2 | 1/1 | 96 | 23.641 | 1.486 | 83 | 0 | 64 | 19 |
| timed | 1 → 2 | 0/0 | 96 | 23.642 | 1.552 | 1 | 0 | 1 | 0 |
| cross | 1 → 2 | 0/1 | 96 | 23.474 | 1.524 | 82 | 0 | 62 | 20 |
| cross | 1 → 2 | 1/0 | 96 | 23.641 | 1.566 | 4 | 0 | 2 | 2 |
| cross | 2 → 1 | 1/0 | 96 | 23.635 | 1.581 | 5 | 0 | 5 | 0 |
| cross | 2 → 1 | 0/1 | 96 | 23.576 | 1.502 | 103 | 0 | 83 | 20 |
| long | 1 → 2 | 1/1 | 512 | 23.648 | 1.523 | 431 | 0 | 349 | 82 |
| cross | 2 → 1 | 1/0 | 96 | 23.613 | 1.587 | 2 | 0 | 1 | 1 |
| cross | 2 → 1 | 0/1 | 96 | 23.641 | 1.550 | 42 | 0 | 36 | 6 |
| cross | 1 → 2 | 0/1 | 96 | 23.603 | 1.487 | 112 | 0 | 102 | 10 |
| cross | 1 → 2 | 1/0 | 96 | 23.637 | 1.561 | 3 | 0 | 1 | 2 |
