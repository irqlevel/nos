---
title: "How nos grew to 256 CPUs, 2 TiB of RAM and 25 Gbit/s Ethernet"
description: "How we moved 512 GiB over TCP in 186 seconds and ran 96 Linux VMs on each of two EPYC servers. And why we initially ran out of room at sixteen."
date: 2026-12-21
updated: 2026-12-22
tags: [hardware, memory, networking, drivers, performance, hypervisor, x86-64]
---

The first time we booted nos on a server with two AMD EPYC 7713 processors, this line appeared on the console.

```
Can't setup page allocator
```

We wanted to find out how much of the 25 Gbit/s on the spec sheet for the Mellanox ConnectX-6 Lx we could get over TCP. The kernel hadn't even reached the network card yet.

We eventually moved **512 GiB in 186 seconds** between two of these machines. The receiver checked the contents and the sender waited for confirmation. That works out to 23.65 Gbit/s of application data. Along the way we changed how the kernel numbers CPUs and learnt how saving a copy could make TCP send the same data twice.

Then we ran **96 Linux VMs on each of those servers**.

## How a machine with 512 GiB ran out of room

The kernel set aside eight regions of virtual memory for the heap, one for each size of block. We needed five more for large buffers that devices access directly through DMA. We still sized each region as if there were eight. On this server the thirteen regions together crossed the 512 GiB boundary where the old layout ran out of room.

We fixed the arithmetic and asked what would happen if we put 2 TiB in the machine. For every 4 KiB page of memory, the kernel keeps a 32-byte record of its state. Divide 2 TiB by 4 KiB and multiply by 32 bytes. That's **16 GiB just to keep track of the pages**. At boot we have to find a contiguous piece of memory big enough to hold those records.

There's another wrinkle. The memory map we get from the firmware has gaps. So the address of the last byte of RAM can be higher than 2 TiB. Our [page tables](/docs/paging) now cover 2.5 TiB of physical addresses, leaving 512 GiB for gaps.

Our two servers have **512 GiB each**. We reserved 400 GiB on each for huge pages. We exercised the 2 TiB boundary in the [memory manager tests](/docs/testing), including a map with a 2 GiB hole. We still have to boot a physical machine with 2 TiB installed.

## How CPU 128 got address 1

Each EPYC 7713 has 64 cores with two hardware threads per core. Two sockets give us 256 logical CPUs. Our first pass through the firmware's processor table found exactly zero.

On previous machines we could get away with reading just one kind of entry. Here the firmware had already enabled x2APIC and used a different kind for every CPU, including the boot processor. Once we could read those entries we brought up four CPUs, then all 256. The firmware had another surprise for us. It listed all the even hardware addresses first, then all the odd ones.

A CPU's number in nos used to be its APIC ID, the address the interrupt controller uses to send it a signal. That left gaps in the numbering on our [previous dual-socket server](/blog/numa-two-sockets). Now the boot processor gets number 0 and the rest get consecutive numbers in firmware order. On this machine CPU 128 has hardware address 1. When the scheduler asks to wake CPU 128, the kernel looks up the address.

It would have been nice to change one constant and be done. But the set of CPUs a task could run on used to fit in one 64-bit word. Now it takes four, and the scheduler, the hypervisor and the modules all have to agree on their layout. Each CPU also has its own idle task. Before you start a single program, that's already 256 tasks.

## The first speedup came from a neighbouring core

Our [mlx5 driver](https://github.com/irqlevel/nos/blob/master/src/crates/drivers/net/mlx5/src/eth.rs) started with one pair of queues per port. The first port was enough for SSH. We connected the second ports of the two machines over a private network and started sending data in each direction in turn.

In the first short tests we sent 1 GiB each way. Here are the figures for the direction from the first machine to the second. A single TCP connection gave us 4.10 Gbit/s. We let the application run near the CPU receiving its packets, preferably on a core sharing the same L3 cache. We got 6.56 Gbit/s. When one core writes data and another reads it straight away, the distance between them matters.

In the next build we tried having the card handle TCP checksums. With offload disabled we got 6.70 Gbit/s. Turning it on for transmit gave us 6.72. Adding receive offload took us to 10.58. Doing all three runs told us which end was doing most of the checksum work.

Next, we had the card split large writes into TCP segments. At the receiving end the kernel could now process several consecutive segments of a connection under one lock. The driver returns buffers to the queue they came from. And we can spread four connections over different queues so that different CPUs can work on them.

## What Ubuntu did on the same hardware

We booted each system in turn and gave it the same job. The application sent 16 KiB blocks. The other machine checked the bytes and confirmed receipt. The table gives medians of four runs per system and setting. This was a separate series before the latest TCP changes.

```chart
type: before-after
max: 25
step: 5
series: { before: Ubuntu, after: nos }
caption: "TCP application throughput in Gbit/s. In the first test on each machine, CPU 64 serviced the queue and CPU 65 ran the application."
groups:
  - rows:
      - { label: "One connection, CPUs 64 and 65", before: 17.08, after: 22.54 }
      - { label: "One connection, automatic", before: 20.55, after: 20.81 }
      - { label: "Two connections, one queue", before: 23.22, after: 18.94 }
      - { label: "Four connections, RSS", before: 23.50, after: 23.64 }
```

| Connections and placement | Ubuntu, Gbit/s | nos, Gbit/s |
|---|---:|---:|
| One, CPUs 64 and 65 | 17.08 | 22.54 |
| One, automatic placement | 20.55 | 20.81 |
| Two, one queue | 23.22 | 18.94 |
| Four, spread across queues (RSS) | 23.50 | 23.64 |

The third row is the one to watch. Ubuntu comes close to filling the link with two connections on a single queue. We still have work to do there. In the last row the two systems are very close in throughput, yet moving one GiB cost the two machines together 1.91 CPU seconds under nos and 1.17 under Ubuntu. The systems account for CPU time differently, but the gap was enough to make us look at where we were spending it.

Why does no row reach exactly 25? Ethernet, IP and TCP headers take time on the wire, as do the gaps between frames. We counted only the bytes the application received.

## We saved a copy and got 477 retransmissions

Normally TCP copies data out of an incoming frame into the connection's buffer. Reading from the connection copies the bytes again. In the experimental `view=on` mode the kernel holds a reference to the frame. When the application reads, the kernel copies the data straight from the frame into the application's buffer.

With four connections this saved about 4.5% of the CPU time. Then we looked at the TCP counters.

| Over 384 GiB in each mode | Ordinary copies | `view=on` |
|---|---:|---:|
| Application throughput, Gbit/s | 23.63 | 23.64 |
| CPU seconds per GiB, both hosts | 1.555 | 1.486 |
| TCP loss probes | 18 | 477 |
| TCP timeouts on the test network | 0 | 0 |

Imagine a sender that has sent its last piece of data and is waiting for an acknowledgement (ACK). If that last packet went missing, there are no later packets to reveal the gap. TCP waits a little and sends another copy. This is a Tail Loss Probe, or TLP. In our test the receiver reported a duplicate 477 times.

We had already found one reason for early probes in the timer. Suppose a packet goes out at 10.9 ms and we need to wait 2 ms. The old code dropped the fraction and set the timer for 12 ms. That left just 1.1 ms of the intended wait. Now we add the wait first and round the result up to 13 ms. The figures in the table above already include this fix.

Could the ACK already be there, waiting for the sender to get around to it? We [took two timestamps](/docs/numa#ack-latency-at-the-sender). The first was when the driver saw a completion in the receive queue and the second when TCP finished processing the ACK. In both modes 99% of the ACKs we timed took at most 15 microseconds. The minimum wait before a TLP in nos is 2000 microseconds.

In just one of the 477 cases the driver had seen the relevant ACK before TCP decided to probe. In 396 cases it still saw an empty queue after that decision. In the remaining 80 we couldn't tell which came first.

So we turned `view` on at just one end and switched the direction of the transfer. With the receiver holding frames we counted 339 probes over 384 GiB. With the setting enabled only at the sender we counted 14.

That tells us where to look next. On the receiver we'll time how long it takes to build an ACK once the data arrives, then how long the reply waits to go to the card. The [plan and results of all 29 transfers](https://github.com/irqlevel/nos/blob/master/plans/mlx5.md) are in the repository. For now, `view` stays off by default.

## How we got 96 VMs running on one server

Once we'd finished the network tests, we wondered how many copies of Linux we could fit on one of these servers. The first sixteen booted. When we tried to start the seventeenth, the [hypervisor](/docs/hypervisor) asked us to make room.

```
hv: 16 vms already -- hv stop one first
```

Room for what? We'd given each VM 4 GiB. Of the 400 GiB we'd set aside for huge pages at boot, 336 GiB were still free.

The VM table had exactly 16 slots. The virtual switch also had exactly 16 ports. We tried starting the seventeenth VM without a network card and got the same message. Then we asked the switch for a port without a VM attached. It told us every port was taken.

We [raised both limits to 128](https://github.com/irqlevel/nos/commit/b05a67b845c4ed92f31894b0862d0ffcaa4feddf). For the next run we picked smaller guests, each with two vCPUs and 2 GiB of RAM. With 128 physical cores and two hardware threads per core, we reckoned we could fit 128 of these guests on the machine. We'd forgotten about the disk.

Each VM had a task in nos that handled its disk I/O. Once the guest had both threads of a core, the hypervisor looked for another free core for that task. Even while the task waited for the disk, no other guest could use that core. At that rate we'd have run out of cores at 64 guests.

Here's what `hv cores` shows for the first VM now.

```
vm 0: cpu 63,191, disks on cpu 63
```

Remember how the firmware listed all the even processor addresses before the odd ones? That's why the two threads of a single core have numbers as far apart as 63 and 191. Now, if a guest fits on one core, its disk worker stays there too. On CPU 63 the worker and the guest take turns. Under a heavy write load they'll compete for CPU time. We haven't measured how much that costs yet.

We stopped at **96 VMs running at once on each server**. We started 48 per socket to leave 16 physical cores on each socket free for the host. On each server nos took all 192 GiB of guest RAM from the huge page pool. Every guest got all its memory on the same NUMA node as its CPUs.

How could we tell whether 192 lines saying `running` meant we actually had 192 responsive Linux systems? We gave all the guests a job to start at the same time. In each VM two processes computed checksums while we read back 8 MiB tagged with that guest's port number from its disk and pinged the host. All 384 checksums matched. Every guest read back its own data and got a ping reply. In every guest, `/proc/interrupts` showed both the disk and the network card had delivered interrupts during the test.

We finished where this story began, with the memory allocator. We shut down every VM and checked the huge page pool one last time. On both servers all 400 GiB were free again.
