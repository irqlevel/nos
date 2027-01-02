# NOS cluster tests on four hosts, 2027-01-02

This report covers [nosctl lifecycle work](nosctl.md), recovery and the
[guest load harness](../docs/testing.md#vnet-and-nbs-at-high-vm-density).
All machines were in the same private subnet. Each had Xeon E5-2650 v2
processors, 32 logical CPUs, about 128 GiB RAM and a 10 Gb/s private
interface. Three used ConnectX-3, one used Intel 82599ES. The four voters
shared encrypted VNet and NBS traffic over these interfaces. NBS used
eight devices, two per host, and three replicas. The OS used RAID1.

The [per-run CSV](nosctl-hardware.csv) summarizes 54 completed runs
with 1756 guest responses. Its rows follow execution order, starting
with a four-guest smoke test. The `ixgbe` and `ixgbe-mlx4-*` stages
follow the NIC updates. The `dense` stage is the first 48-guest
series. The last four stages cover migration, restored balance, a
single-host receive queue trial and the final uniform deployment.
Empty fields indicate missing instrumentation or an inapplicable metric.
The host interface counters include background traffic. The per-node
`rx_full` columns count tunnel queue drops over a sample window that
starts before guest traffic and ends close to the end of the run.

## Setup and interpretation

Every disposable Ubuntu 24.04 guest had two vCPUs, the IvyBridge CPU
profile, one 8 GiB thin NBS clone and one encrypted VNet port with a
private firewall. The first guest on each host had 16384 MiB, each
additional guest 7424 MiB. The two growth commands were
`grow --per-host 1 --memory-mib 16384` and
`grow --per-host 12 --memory-mib 7424` with measurements at six per host.
At twelve per host the guests had 96 vCPUs and 383 GiB in total.
Each host admitted 24 of 32 logical CPUs and reported about 100250 MiB
used of 131037 MiB (76.5%, including host allocations).

The table uses the sum of rates from 20-second guest runs. Every VM
sent one TCP stream to a guest on the next host and received one. The
sender checked the receiver's byte count. Gbit/s is aggregate TCP
payload across four links. Every disk worker used a prefilled 128 MiB
file with Linux direct I/O at queue depth one and sampled file contents
after the timed phase. Sequential operations used 256 KiB blocks.
Writes included a final data sync, and each random 4 KiB write included
a data sync of its own. Mixed load combined the latter with TCP.
The working set can fit in host caches. These short runs describe a
repeated, hot working set. They do not predict cold-disk throughput,
long-term endurance or the time to populate empty volumes.

## Results

The 24-guest columns are one run each. The 48-guest columns are two
separate repetitions. The initial kernel was `00b675aa`. The network
changes used `d02ff067` on Intel and `2382468e` on ConnectX-3.
The last two columns also include the NBS mailbox adjustment in
`5e2bd83a`. Each guest was running and answered an independent serial
probe before the high-density series.

| Workload | 24 baseline | 24 updated NICs | 48 first | 48 second |
|---|---:|---:|---:|---:|
| TCP, Gbit/s | 5.32 | 17.22 | 16.45 | 16.89 |
| Sequential read, MiB/s | 1909 | 1998 | 2167 | 2108 |
| Sequential write, MiB/s | 125 | 674 | 671 | 668 |
| Random read, IOPS | 64975 | 66240 | 102235 | 105193 |
| Random sync write, IOPS | 13064 | 23033 | 28947 | 29693 |
| Mixed TCP, Gbit/s | 6.02 | 15.03 | 13.70 | 13.92 |
| Mixed sync write, IOPS | 2858 | 5798 | 10713 | 10605 |

Latency below is the median of guest p99 values in milliseconds. Each
number describes a typical guest's tail. The worst guest's p99 in the
two high-density sequential write runs was 86.69 and 85.32 ms.

| Workload | 24 baseline | 24 updated NICs | 48 first | 48 second |
|---|---:|---:|---:|---:|
| Sequential read | 8.36 | 8.62 | 18.57 | 19.11 |
| Sequential write | 308.33 | 26.02 | 70.59 | 68.71 |
| Random read | 1.04 | 0.94 | 1.22 | 1.20 |
| Random sync write | 3.32 | 1.85 | 2.69 | 2.62 |
| Mixed sync write | 24.39 | 7.88 | 8.59 | 8.88 |

Measured mean host CPU activity during mixed traffic was 51.8% and
52.1% from the idle counters. Placement alone cannot predict that
figure. Sequential write throughput levelled off as concurrency rose
while guest p99 more than doubled. Shared network traffic reduced
the 48-guest sync write rate to about 36% of its isolated rate.
The next storage experiment should separate replication from guest
traffic and sweep the request depth and working set while measuring
the device queues. The data here does not isolate a disk limit.

## Findings and checks

* Intel posted 8192 RX buffers into a pool of 4096. During the original
  24-guest TCP run alone, 2533150 pool misses triggered allocations and
  address translation on the data path. Sizing the pool from the PCI
  inventory increased it to 16384 on this host. Misses stayed at zero
  throughout the 48-guest series. At 24 guests updating just this host
  gave 9.21 Gbit/s TCP and 532 MiB/s sequential writes.
* Deeper receive queues on the first ConnectX-3 raised inbound TCP on
  that link from 1.53 Gbit/s to 4.46 and 4.43 Gbit/s. Retransmissions
  fell from 6013 per GiB to 865 and 668. All three adapters reported
  four 1024-entry lanes on each port. Each host was rebooted separately
  with a trial slot and an intact rollback slot. RAID1, the public API,
  the private interface and quorum were verified before commit.
* When a server rejoined more sets than the concurrent repair limit,
  a writer's volume-wide flush could repeatedly interrupt unrelated
  joins for ten minutes. With the [repair check](../docs/nbs.md#repair),
  the leader confirmed that the other set was already down. The open
  record stayed available to the copier. All groups returned to three
  replicas in about 145 seconds while the other 18 guests kept running.
  The metadata service and chunk server were updated on every host.
* The eighth guest initially failed to attach its disk. The 64 MiB
  per-module IPC budget already held seven 8 MiB disk reservations
  and over 4 MiB of service queues. Reducing the guest mailbox and
  outstanding read limit together kept headroom for service traffic.
  Twelve disks and services used 46.06 MiB per host. The original
  eighth clone booted without replacement.
* Four concurrent reads triggered two busy handshake resets on one API.
  The updated client completed all four. With the first seed offline,
  a read from a reachable node with a 24-second deadline took 6.7 s
  before bounding the initial connection and 2.6–3.4 s afterwards.
  Regression tests check the handshake retry limit and a single create.

## Receive queue experiment

After balancing, the 82599ES host still ran out of receive jobs in the
encrypted tunnel. Only that host changed for the following comparison.
Each run lasted 20 seconds with 48 guests. The final two rows use 128
jobs and the others use 80. The packet counts are deltas of `rx full`
on this host, not counters from the physical NIC.

| Receive jobs | TCP Gbit/s | TCP drops | Mixed Gbit/s | Mixed drops | Mixed IOPS | Mixed p99 ms |
|---|---:|---:|---:|---:|---:|---:|
| 80 | 16.49 | 22237 | 13.82 | 15006 | 10848 | 8.53 |
| 128 | 17.06 | 13868 | 14.19 | 4128 | 10639 | 8.69 |
| 128 | 17.17 | 13595 | 14.25 | 3909 | 10694 | 8.69 |

This reduced loss but left a measurable backlog. Each additional job
reserves scratch space for up to 32 frames. The extra 48 jobs cost
roughly 6 MiB per active tunnel pool. Further changes should measure
worker scheduling, head-of-line blocking and per-link retransmissions
alongside the disk latency before increasing memory again.

## Final uniform deployment

The final pass ran each workload for 30 seconds with the same
`hv.ko` on all four hosts, each reporting `rx depth 128` (change
`22098455`). All 48 guest boot IDs matched before and after the
series. The workload checked application byte counts and sampled disk
contents. NBS reported zero lost answers on all four chunk servers.

| Workload | Aggregate rate | Median guest p99, ms | Worst guest p99, ms | Mean host CPU busy |
|---|---:|---:|---:|---:|
| TCP | 17.03 Gbit/s | — | — | 44.1% |
| Sequential read | 2235 MiB/s | 16.74 | 17.39 | 11.1% |
| Sequential write | 689 MiB/s | 66.45 | 92.15 | 18.1% |
| Random read | 102437 IOPS | 1.17 | 1.40 | 23.4% |
| Random sync write | 31381 IOPS | 2.41 | 2.64 | 28.5% |
| Mixed | 14.23 Gbit/s + 10763 IOPS | 8.66 | 10.93 | 52.8% |

The sums count each stream once and exclude TCP, tunnel and replication
overhead. The Intel host still dropped 16322 datagrams in the TCP run
and 7327 during mixed load at the receive job limit. TCP retransmissions
remain material. A successful transfer does not imply lossless transport.
Repeat with a longer working set and explicit latency objectives before
using these rates for capacity planning.

## Operations under load

A 7424 MiB VM moved during a 90-second random read across all 48 guests.
The cluster delivered 102419 IOPS. Migration took about 19 s including
the client checks, with two copy rounds and a reported 379 ms pause.
The VM kept its UUID, IP, NBS volume number and VNet port. Both owner
generations advanced. The placement changed to 12/12/13/11.
`vm balance --dry-run --min-gain 4` proposed a six-point improvement.
Confirming the proposed UUID moved another guest, with a 504 ms pause,
and restored 12 guests per node. All 48 Linux boot IDs matched before
and after both moves. This exercised explicit balancing. The default
automatic threshold is ten points.

Maintenance evacuation, a managed live move, repeated manifest application
and one-pass repair of host settings were also exercised on hardware.
Crash recovery and fencing were exercised in QEMU by terminating the
owning QEMU process, checking the surviving guest and bringing the old
host back. Physical power fencing was outside this run. Production HA
still needs independent fencing evidence.
