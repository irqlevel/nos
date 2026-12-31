# nos documentation

- [Features](features.md) — everything the kernel does today, by subsystem
- [Build](build.md) — native and Docker builds, arm64, the undefined-behaviour flavours (`UBSAN=1` for the C++, `RUSTUB=1` for the Rust), the disk image, the system image, BIOS vs. UEFI on the ISO
- [Run](run.md) — QEMU on x86-64 (KVM, TCG, OVMF) and arm64 (HVF), Google Cloud
- [Install](install.md) — nos on a server: the release's system image poured onto a partition with `nos-install`, booted once through the server's own GRUB, updated, rolled back
- [Real hardware](real-hardware.md) — the Dell laptop, dedicated servers and two Yandex Y4N hosts running Linux and Windows Server guests on AMD EPYC
- [Debug](debug.md) — GDB, getting a log off a box with no serial port
- [Tests and gates](testing.md) — the self-tests every boot runs, the smoke boots, and the gate each subsystem has for what a smoke boot cannot notice: what it checks and when to run it
- [Kernel parameters](kernel-parameters.md) — `smp=`, `maxcpus=`, `console=`, `dhcp=`, `udpshell=`, `netconsole=`, `loglevel=`, …

How it works, by subsystem:

- [Boot](boot.md) — GRUB/Multiboot2 and the Linux `Image` protocol to `boot: complete`, on both architectures, and how the APs come up
- [Paging and memory](paging.md) — the bootstrap linear map, the real page table, the free list, the allocators, MMIO and W^X, TLB shootdown
- [NUMA](numa.md) — the nodes a machine of several sockets is, from its SRAT and SLIT: free pages by node, the zeroing and the huge pool by node, the scheduler's preference, a guest's memory on its CPUs' node, and what `numabench` measures
- [Scheduler](scheduler.md) — per-CPU run queues, the context switch, preemption, blocking and load balancing
- [Interrupts](interrupts.md) — the IDT and IOAPIC, MSI-X and MSI, GICv3 and the ITS, IPIs, NMI, IRQ balancing, deferred work
- [Profiler](profiler.md) — sampling on a performance counter or the tick, and how to read a `profile` report
- [Tracepoints](tracing.md) — events recorded as they happen into each CPU's ring, turned on and off with `trace`, and read back merged by time
- [memsites](memsites.md) — who holds Rust's heap: the live blocks by the site that allocated them, to the file and the line
- [HTTPS](tls.md) — how `wget https://` works: the transport seam, rustls in `no_std`, certificates, and what it costs
- [Randomness](random.md) — the ChaCha20 pool, the entropy sources each machine turns out to have, and what timing jitter is worth
- [Rust in the kernel](rust.md) — how the crates are layered, how a kernel service reaches Rust, the type each shape that used to need `unsafe` has now, a map of `kcore`, and how a driver is written
- [Filesystems](filesystems.md) — the root filesystem and `root=`, the file API, what the ext2 driver writes and how, making and checking a root image
- [File logs](logs.md) — lines kept for a person in files under `/logs` rather than in the kernel log -- `net.log` (TCP's connections, sshd's sessions), `hv.log` (what became of each VM), `nbs.log` (NBS's metadata's history): written from anywhere without waiting, rotated by a file's size and all the files' together, a place that says too much held to a rate, what a line costs, and what happens when one cannot be written
- [nosctl](nosctl.md) — install the native Linux or macOS client, enroll hosts, inspect the cluster and manage VMs
- [The host API](api.md) — what nos is managed through by programs: a module serving the management bus over TLS 1.3 to clients let in by their keys, its routes and stream, its roles, its folder, and `nosctl`
- [Raft](raft.md) — consensus as a crate of its own: a member as a state machine with no I/O, driving it, bootstrapping a group, and what the fuzzer holds it to
- [The cluster's registry](cluster.md) — one list of a cluster's hosts, their keys and addresses, kept by every host through Raft: making a cluster, inviting and joining a host, removing one, and how ipcnet is told its peers
- [NBS: its metadata service and its chunk servers](nbs.md) — the replicated block storage, as far as it is built: its metadata service -- an NBS cluster's members, its hosts' chunk servers and devices, and its volumes, each chunk placed on three hosts, kept by every member through Raft; a host offered the cluster as an incarnation of its own, a host that lost its state told apart from the member it was, and a member whose state forked from the leader's stopped -- and its chunk servers: each host's devices in a format of NBS's own that a power cut leaves good, the chunks written, read, fenced, opened and closed, freed as the metadata says, every request the cs has not checked checked with its own host's mds; `nbs io` to write and read a volume from the shell
- [The management bus](mgmt.md) — where the kernel's layers and modules answer by name what the host API and the `mgmt` command ask: providers, methods and descriptors, calls, jobs, and what keeps a call out of a module that is gone
- [The message channel](ipc.md) — named mailboxes that modules and the image's tasks talk through: addresses that are looked up, names under a module's own namespace, monitors whose Down is never lost, watches, and what is closed after a module that left something open
- [Loadable modules](modules.md) — kernel services written in Rust, built into `.ko` files and put into a running kernel with `insmod`: writing one, building it, and how the loader maps, binds, relocates and protects it
- [netblk](netblk.md) — an NVMe disk served over UDP by a module, zero-copy both ways: the data path from NIC to disk and back, the protocol, and how Linux compares
- [sshd](sshd.md) — an SSH server in a module: logging in with an Ed25519 key, starting it at boot from `/etc/rc`, what it speaks and what it refuses, how the protocol crate and the kernel's side divide the work
- [The hypervisor](hypervisor.md) — a type-1 hypervisor as Rust crates and a module that can be taken back out: why a module, where the `unsafe` is confined and how it is counted, AMD-V before Intel VT-x and what QEMU's TCG gives, what the extension costs a CPU while it is on
- [vnet: the cluster's networks for VMs](vnet.md) — networks a cluster's VMs share across its hosts, kept through Raft: making them, a VM on one, the cluster's firewalls, the sealed tunnel between hosts, public addresses one to one on any host's VM, what is seen when something fails

Tools:

- [UDP remote shell](udp-shell.md) — run shell commands over the network with `scripts/udpsh.py`
- [Netconsole](netconsole.md) — stream the kernel log over UDP to `scripts/netconsole.py`
- [Shell commands](shell-commands.md) — the full command reference
- [nosh](nosh.md) — write, check and run nos scripts, share functions and handle failures
- [Deployment](deploy.md) — set up a cluster, VNet, NBS and the panel from one coordinator
- [Project layout](project-layout.md) — where things live in `src/`

The roadmap (bare-metal cloud node running Linux guests under a Rust
hypervisor, stages 0–5) is in [`plans/README.md`](../plans/README.md); what
the kernel is being built to be, and the coding conventions that follow from
it, are in [`CLAUDE.md`](../CLAUDE.md).
