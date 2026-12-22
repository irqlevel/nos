---
title: "How nos grew to 256 CPUs, 2 TiB of RAM and 25 Gbit/s Ethernet"
description: "How we moved 512 GiB over TCP in 186 seconds and ran 112 Linux VMs per server, each with 4 GiB of RAM. Why did we run out of room at sixteen?"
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

Then we booted **112 Linux VMs on each server**, with two vCPUs and 4 GiB of RAM apiece.

## How a machine with 512 GiB ran out of room

The kernel set aside eight regions of virtual memory for the heap, one for each size of block. We needed five more for large buffers that devices access directly through DMA. We still sized each region as if there were eight. On this server the thirteen regions together crossed the 512 GiB boundary where the old layout ran out of room.

We fixed the arithmetic and asked what would happen if we put 2 TiB in the machine. For every 4 KiB page of memory, the kernel keeps a 32-byte record of its state. Divide 2 TiB by 4 KiB and multiply by 32 bytes. That's **16 GiB just to keep track of the pages**. At boot we have to find a contiguous piece of memory big enough to hold those records.

There's another wrinkle. The memory map we get from the firmware has gaps. So the address of the last byte of RAM can be higher than 2 TiB. Our [page tables](/docs/paging) now cover 2.5 TiB of physical addresses, leaving 512 GiB for gaps.

Our two servers have **512 GiB each**. We initially reserved 400 GiB on each for huge pages. We exercised the 2 TiB boundary in the [memory manager tests](/docs/testing), including a map with a 2 GiB hole. We still have to boot a physical machine with 2 TiB installed.

## How CPU 128 got address 1

Each EPYC 7713 has 64 cores with two hardware threads per core. Two sockets give us 256 logical CPUs. Our first pass through the firmware's processor table found exactly zero.

On previous machines we could get away with reading just one kind of entry. Here the firmware had already enabled x2APIC and used a different kind for every CPU, including the boot processor. Once we could read those entries we brought up four CPUs, then all 256. The firmware had another surprise for us. It listed all the even hardware addresses first, then all the odd ones.

A CPU's number in nos used to be its APIC ID, the address the interrupt controller uses to send it a signal. That left gaps in the numbering on our [previous dual-socket server](/blog/numa-two-sockets). Now the boot processor gets number 0 and the rest get consecutive numbers in firmware order. On this machine CPU 128 has hardware address 1. When the scheduler asks to wake CPU 128, the kernel looks up the address.

It would have been nice to change one constant and be done. But the set of CPUs a task could run on used to fit in one 64-bit word. Now it takes four, and the scheduler, the hypervisor and the modules all have to agree on their layout. Each CPU also has its own idle task. Before you start a single program, that's already 256 tasks.

## The first speedup came from a neighbouring core

Our [mlx5 driver](https://github.com/irqlevel/nos/blob/master/src/crates/drivers/net/mlx5/src/eth.rs) started with one pair of queues per port. The first port was enough for SSH. We connected the second ports of the two machines over a private network and started sending data in each direction in turn.

In the first short tests we sent 1 GiB each way. Here are the figures for the direction from the first machine to the second. A single TCP connection gave us 4.10 Gbit/s. We let the application run near the CPU receiving its packets, preferably on a core sharing the same L3 cache. We got 6.56 Gbit/s. When one core writes data and another reads it straight away, the distance between them matters.

In the next build we tried having the card handle TCP checksums. With offload disabled we got 6.70 Gbit/s. Turning it on for transmit gave us 6.72. Adding receive offload took us to 10.58. Doing all three runs told us which end was doing most of the checksum work.

## Why didn't TSO make us faster?

The application calls `send` with 16 KiB of data. Our MTU is 1500 bytes. Allow 20 bytes each for IPv4 and TCP headers without options and there's room for 1460 bytes of data per packet. That single write takes 12 packets. Eleven carry 1460 bytes each and the last one carries 324.

The ConnectX-6 Lx can do TCP Segmentation Offload (TSO). Give the card a header to work from, a list of buffer addresses and a segment size. It splits the data, fills in each packet's sequence number and computes its checksums. The same 12 packets go out on the wire.

Our [first implementation of TSO](https://github.com/irqlevel/nos/commit/e99ab86dd1cf6a55fe2549cada4b127336e3f498) let the driver group up to eight consecutive segments into one request. We alternated runs with and without TSO. In each mode we sent 1 GiB four times over a single connection, twice in each direction.

| Across four transfers | TSO off | TSO in the driver |
|---|---:|---:|
| Frames sent | 3,145,748 | 3,145,748 |
| Work requests sent to the card | 3,145,748 | 551,980 |
| Median TCP throughput, Gbit/s | 10.22 | 10.09 |

The card got **82% fewer work requests**. Where did the savings go?

By the time the driver saw our 12 packets, TCP had already allocated a buffer for each one, copied the data and built all the headers. Now the driver had to read those headers to work out which packets it could send together.

On the [second attempt](https://github.com/irqlevel/nos/commit/763e6c19007ca46abbf35b2925dcfe84e4cda7e4) we let TCP make that decision. It already knows which bytes are consecutive and how much it's allowed to send. In `tso=bulk` mode, now the default on our cards, it builds one header for the group and passes the driver up to eight data buffers. The card reads them using a scatter/gather list, so we don't have to copy them into one contiguous buffer first. TCP still keeps track of each segment boundary. If the third packet goes missing, it can retransmit just that packet.

In a separate experiment we timed the work TCP did to prepare the data. With the driver grouping packets, that took an average of 269 ns per KiB. With TCP doing the grouping it took 135 ns. We'd saved time in one part of the sender. The other server still had just as much work to do.

## How GRO sped up the receiver even as it sent more ACKs

The second server was still getting all those small packets. By the time the kernel checked the card's receive queue there were often dozens of segments from one connection waiting for it.

We taught [the receiving side of TCP](https://github.com/irqlevel/nos/blob/master/src/crates/layers/net/src/tcp/gro.rs) to process them together. This is Generic Receive Offload (GRO), done in software. TCP can take up to 64 frames in one pass. It checks each segment, makes sure the bytes are consecutive and processes a run under one connection lock. A gap ends the run. We never wait for another packet to arrive to fill a batch.

Take a run of 32 segments. In `pair` mode we still acknowledge every two segments. That gives us 16 acknowledgements (ACKs). We can queue all 16, then tell the card once that there's work to do. That write to a register on the card is called a *doorbell*.

Here's what we counted at the receiver over 1 GiB in the next build. We kept one connection, one queue and `tso=bulk` at the sender. We ran each mode four times, twice in each direction.

| At the receiver | GRO off | GRO in `pair` mode |
|---|---:|---:|
| Average frames sent back | 393,223 | 405,432 |
| Average doorbell writes | 393,223 | 24,589 |
| Average connection lock acquisitions | 98,482 | 24,759 |
| Median TCP throughput, Gbit/s | 10.37 | 15.06 |

Where did the extra ACKs come from? If a run has an odd number of segments, we acknowledge the last one straight away. Enough runs ended that way to push the return traffic up a little. Yet we rang the doorbell **16 times less often** and took the connection lock about a quarter as often.

We tried sending one ACK every 32 segments or at the end of the run, whichever came first. The median for a single connection went up to 18.26 Gbit/s. In another series we deliberately put four connections on four separate queues. We got 23.548 Gbit/s with `pair` and 23.555 Gbit/s with an interval of 32. That difference hardly seemed worth slowing down the feedback to the sender. We kept `pair` in the automatic mlx5 profile.

## How changing port numbers bought us nearly 8 Gbit/s

One of our most successful experiments was changing the TCP port numbers. With four connections and `tso=bulk`, median throughput went from 13.81 to 21.49 Gbit/s. We hadn't changed a line of code between runs.

We'd started with four consecutive listening ports. The card spread incoming data across four queues, yet sometimes all four connections sent through a single queue. We picked port numbers that spread the work at both ends and checked the counters on each queue.

Today Receive Side Scaling (RSS) lets the card pick a receive queue using both IP addresses and both TCP ports. For transmit, nos assigns queues to new connections in round-robin order. Data, ACKs and retransmissions stick to that local queue for the life of the connection. Two connections can still land on the same receive queue.

What about a server where all the clients connect to one port? We opened four connections to port 39244. The nos client gave them four consecutive port numbers. For this case we added `rss=service`, which uses the low two bits of the client port to steer those connections to four different queues. If a client only picks even numbers, half the queues will sit idle. That's why this mode is opt-in.

<details>
<summary>What we did with memory, queues and locks</summary>

- **NUMA and the CPU cache.** The kernel follows PCIe bridges and reads the ACPI tables to find the node nearest the card. Both ports on each of our machines turned out to be on the second socket. That's where nos places the queues, a reserve of TCP buffers and the tasks polling the card. A worker starting up to handle a connection can pick a core that shares its L3 cache with the CPU that received the packet.
- **DMA and buffer recycling.** The card writes data straight into the network stack's buffers. As the driver walks the queue it prefetches the start of incoming frames into the CPU cache. When a buffer is free we try to return it to its original queue. On transmit the driver holds on to buffers until the card finishes reading them.
- **Queue depth.** On our machines we had enough memory for 4096 buffers in each of a port's four receive queues, up from 1024. The extra room helps when packets arrive in a burst while the CPU is still working through the previous batch. We also tried `burst` mode. If the driver picked up a full batch of 64 frames, it could go back for up to three more batches straight away.
- **Two flows on one queue.** If the segments of two connections alternate, GRO sees a lot of short runs. We tried `flows=on` to group them by connection within the batch already in hand, preserving byte order in each stream. A gap, a third flow or a control packet leaves the original order intact.
- **TCP windows.** For large transfers we reserve 512 KiB buffers on each NUMA node. We tried combining them into 1 MiB and 2 MiB windows. A larger window lets the sender have more data in flight before it needs an ACK, but the local reserve then serves fewer connections.
- **Copies.** The TCP buffer is split into 16 KiB sections. In `gather` mode we copy data from several frames straight into its final position, locking each section once. We also tried keeping references to outgoing frames for retransmission and reusing their memory once the peer had acknowledged the data and DMA had finished.
- **Acknowledgements.** The sender can process up to 32 eligible ACKs under one lock. Each still updates TCP's state. In the experimental `fast` mode we advanced the send buffer past several acknowledged segments in one go when there were no gaps or retransmissions. We also tried releasing the connection lock earlier during sends, limiting how much work we do at a time and giving a full transmit queue time to drain.
- **Measurement.** We keep GRO counters per CPU so the cores don't fight over a cache line. On the sender we timed one operation in 64. Each interface's settings can change between transfers. The [documentation](/docs/numa#tcp-receive-coalescing) covers the commands, counters and conditions that send a packet back to ordinary processing.

</details>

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

That 512 GiB transfer in 186 seconds used `view=on`. Four connections to port 39244 carried 128 GiB each. With `rss=service` each got its own queue. We used `tso=bulk` at the sender and let the receiver acknowledge up to 16 segments at a time in this experiment. To see how much CPU time `view` itself saved, we sent 96 GiB four times in each mode, keeping the ACK interval fixed and changing only `view`.

We saved about 4.5% of the CPU time. Then we looked at the TCP counters.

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

## Where does GSO fit in?

Linux running in a VM has another option. It can hand the [virtual NIC](/docs/hypervisor#offloads-both-ways) up to 64 KiB at a time and tell it how large the segments should be. That's what the `gso_type` and `gso_size` fields in the `virtio-net` header are for. GSO stands for Generic Segmentation Offload.

In nos this path handles TCP over IPv4. If both VMs live on the same host and the receiving guest can take the whole write, the virtual switch can pass it along intact. Why split it into forty-odd packets if the VM next door is about to put them back together?

If the guest is on a different server, the hypervisor [segments the data in software](https://github.com/irqlevel/nos/blob/master/src/crates/hypervisor/hv/src/devices/offload.rs) to fit the virtual network's MTU. It builds each segment directly in the buffer that will go through the tunnel. At the far end, GRO can put consecutive segments back together before passing them to the guest.

In the 23.65 Gbit/s test, both applications ran directly on the nos hosts. The ConnectX-6 Lx did the segmentation. There was no separate software GSO step in that measurement.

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

That got us to **96 Linux VMs per server**, 48 on each socket. Each guest had 2 GiB of RAM. We shut them all down and checked the allocator. All 400 GiB of huge pages were free again on both machines.

## What it took to run 112 VMs with 4 GiB each

We wanted to try the original 4 GiB guests again. We had 32 physical cores to spare on each host. What if we gave half of those to another 16 VMs?

We needed 448 GiB of guest RAM per host. On paper that left 64 GiB for nos. The catch was that the allocator had already spent a few GiB keeping track of every page in the machine. Then it wanted to keep another 64 GiB free when it built the huge page pool. Even if we asked for 448 GiB, we'd come up a few GiB short.

For this run we added a boot option, `hugekeep`, to set how much ordinary memory to leave free at that point. We kept the usual reserve for a running kernel. Here's what we booted with on both servers.

```
hugepages=456G hugekeep=48G
```

Why 456 GiB? The pool is split in proportion to the free memory on each NUMA node. One socket got about 226 GiB and the other got 230. Each needed 224 GiB for its 56 guests. Those extra 8 GiB gave us room for the uneven split. Every guest got all its memory on the same socket as its two vCPUs.

We now had **224 lines saying `running`** across two consoles. How many of those Linux kernels would actually answer?

We gave all the guests a job to start at the same time. In each VM two processes computed checksums while the guest read back 8 MiB tagged with its port number from disk and pinged the host. All 448 checksums matched. Every guest read its own data and got a reply. In every VM, `/proc/interrupts` showed that both the disk and the network card had delivered interrupts.

We left them running. Each server still had 16 physical cores free, eight per socket, and about 49 GiB of ordinary memory available. **112 is the most we've run on one host so far.** These were small Alpine Linux systems booting into BusyBox. They spent most of their time waiting for us to give them something to do.

So we measured the wait, too. Over two minutes, the 224 vCPU threads on each host used about 150 milliseconds of CPU time per second between them. That's roughly 1.34 milliseconds per idle VM per second. It includes the work Linux does inside the guest and the time nos spends handling its exits on those threads. The host also spent time on interrupts and polling the network cards.
