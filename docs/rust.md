# Rust in the kernel

Everything that sits on the fundamentals is Rust: every driver, the virtio
bus, the block layer, the network layer, the filesystems, the TLS client,
the SSH protocol and every loadable module. It is a cargo workspace,
`src/crates/`, that compiles to a `#![no_std]` `staticlib` (`libkernel.a`)
linked into the kernel; the crates are listed one by one in
[Project layout](project-layout.md), and modules have a page of their own,
[Loadable modules](modules.md).

The rules are in [`CLAUDE.md`](../CLAUDE.md): new code is Rust unless it has
to be C++, and Rust is written with as little `unsafe` as the job allows,
with what is left in `kcore` and at the C ABI rather than in the layers.
This page is how those rules are kept: how the crates are layered, how a
kernel service reaches Rust, the type each shape that used to need `unsafe`
has now, a map of `kcore`, and how a driver is written.

## The layers

```
base/ffi/                           raw extern "C" declarations, and nothing else
base/kcore/                         safe RAII wrappers around kernel services
common/                             no kernel in them: the frame formats, the wires, raft, the formats, the CRCs
layers/{block,net,fs,tls,mgmt,ipc}  the layers
drivers/                            by what they drive, over block, net, virtio (drivers/virtio) and kcore
kernel/                             entry points, the global allocator: what C++ calls
base/kmod/ + modules/               loadable, by area, each linked on its own, over kcore
```

Inside the kernel image the crates call each other as crates: a disk's
driver depends on `block` and a NIC's on `net`, `fs` depends on `block`,
`net` on `fs` (for `wget`) and on `tls`. `tls` sits *below* `net`, so it
takes the connection it speaks over as a trait, `tls::Transport`, which
`net`'s HTTP client implements over a TCP connection.

The crates under `common/` have no kernel in them at all, and that is what
they are for: `netwire` (the frame formats and the internet checksum), `ssh`
(the protocol), `crc` (every CRC a format is checked by) and the rest. A
loadable module is linked on its own and cannot link a layer -- the layer's
statics would be a second copy -- but it can link these, so what the
network layer and the `netload` module both need of a frame is written once;
and so can hvboot, which runs in a guest, and the host's fuzzers, which
cannot link the kernel either. None of them has `unsafe`, and each says so
(`#![forbid(unsafe_code)]`): what needs it belongs in `kcore`.

The C ABI is for what is on the other side of a link: C++, and a module,
which is linked on its own and can share no other seam with the kernel.
`kcore`'s `block`, `net`, `tcp` and `fs` modules are exactly that: those
layers *as a loadable module reaches them*. The image gets its disks, NICs,
connections and files from the crates themselves; what it takes from those
four modules is what the two sides of the ABI have to agree on (`BlockIo`,
`SubmitError`, the `IO_*` and `SUBMIT_*` codes) and the few calls by which
the net layer asks C++ what the command line said and replays the log. A
`kernel_*` name defined in Rust that no module imports and no C++ calls has
no reason to exist.

On the C++ side there is no `src/base/{block,net,fs}` and no C++ view of any
of those layers. A C++ file that needs one declares the `rust_*` /
`kernel_*` calls it makes where it makes them: the tracer and the panic path
into netconsole and the disk log, the idle path into the receive poll, boot
into the frame pool, TCP, the services and the mounts, the C++ part of the
shell into files.

**Small functions that cross a crate boundary are `#[inline]`.** The build
has no LTO, so a function in another crate can only be inlined if its body
travels with the crate's metadata, and for anything that is not generic that
takes the attribute. Without it a two-instruction accessor is a call, with
its own bounds checks that the caller's cannot cancel -- and a module pays it
twice over, being another crate to everything. That is what `netwire`'s
accessors and header writers carry it for, and `kcore`'s per-frame wrappers
(`Lent`, `NetFrame`, `TxBatch`, `cpu::id`, `time::boot_time_ns`; the ring,
the event and the block calls had it already). It was measured, not
guessed. Moving the frame formats out of `net`, and the load target out of
the image, took its echo handler from 8 calls a packet to 18; with the
attributes it is 10, seven of them the calls into the kernel that a module
cannot avoid. In the image the same move took TCP's `send_segment` from 1
call into the formats to 4 and ICMP's echo answer from 5 to 8; with the
attributes both have none, and there are 2 such call sites left outside the
self-test where there were 57. Count them the same way after adding to
either crate:
`llvm-objdump -d -C` on the `.ko` or the kernel, and the `bl` instructions in
the handler.

One consequence: a disk's or a NIC's driver cannot be a loadable module
today. It registers with its layer as a trait object from inside the image,
and there is no C name for a module to bind. A module *uses* disks and NICs
(`kcore::block::Disk`, `kcore::net::Nic`); it does not provide them.

## Adding a kernel service

Three steps, and a module gets the service by the same three, because the
module export table is generated from the `ffi` declarations:

1. the C++ function in `src/base/kernel/rust_ffi.cpp`;
2. its raw declaration in `src/crates/base/ffi/src/<module>.rs` (+ `pub mod` in
   `base/ffi/src/lib.rs`);
3. the safe wrapper in `src/crates/base/kcore/src/<module>.rs` (+ `pub mod` in
   `base/kcore/src/lib.rs`).

**`base/ffi/`** holds `extern "C"` declarations and `#[repr(C)]` structs and no
logic. Every pointer is raw (`*mut u8`, `*const u8`): no reference crosses
the boundary. A kernel object is an opaque handle, 0 for null or failure:
a `usize` mostly, a `u64` for a mailbox, a provider, a job or an event. The blocks are `unsafe extern "C" { .. }` -- **at the start of a
line**, which is what the Makefile's module export table looks for -- and a
function that is sound for *any* argument at *any* time is declared
`pub safe fn`, so that calling it needs no `unsafe` block and the blocks
that are left mean something.

Check the definition before writing `safe`. It qualifies if it is a C++
function that takes plain values and validates them (soft IRQ types are
range-checked), or a Rust export that is itself a safe `extern "C" fn` and
only looks its handle up in a table. It does not if it takes a buffer, a
callback or a C++ handle. PCI configuration access goes through the device
wrapper. Both architectures check the BDF and the original offset before
selecting a register. `irq_restore` and `preempt_enable` can open a window
inside somebody else's critical section. A change of the
declarations changes the digest every module's header carries, so modules
are rebuilt with the kernel ([What a module may
call](modules.md#what-a-module-may-call)).

**`base/kcore/`** is where a handle becomes a type. Whatever needs cleanup
implements `Drop` calling the matching `kernel_*_destroy` / `kernel_*_stop`
/ `kernel_*_put`; a handle that must not be `Send`/`Sync` carries
`PhantomData<*const ()>`; ownership crosses to C++ by value, inside the
wrapper, so no call site has a `forget` to remember.

**`rust_ffi.cpp`** is the C++ side, and all of it lives in that one file.
What it creates -- a lock, an event, a task, an MSI-X table -- it
heap-allocates with `mm::talloc<T, RUST_ALLOC_TAG>()`, and its handle is
the pointer cast to `unsigned long`, 0 for failure. The callbacks' pools --
line interrupts, timers, MSI-X -- are static storage, each adapter made in
place by placement new, under a `RawRwSpinLock`: read-locked in the
handlers, write-locked with interrupts saved to register or unregister;
their handles are slot numbers with a generation, as a command's are. The
Rust side's handles are its own: a slot and a generation for files, images,
queues, events, claims and TCP connections, a mailbox's, provider's or job's
`u64` -- each looked up, never dereferenced, and one kept past its object's
end names nothing, not the slot's next tenant.

## Where `unsafe` goes

The layers (`layers/block/`, `layers/net/`, `layers/fs/`) and the drivers are ordinary Rust. What is left of
`unsafe` in them is where a pointer and a length arrive from C++ or from a
module, an `unsafe impl` saying a structure is plain words, and the entry
point C++ calls a crate by. Everything else that used to need it has a
`kcore` type, listed below, with the reason it is sound in the type's own
comment.

When the shape you need has no type, add the type to `kcore` -- once, with
that reason in its comment -- rather than an `unsafe` block at every use.
And do not lower the count by hiding it: a pointer kept as a `usize`, a
macro that folds ten blocks into one, a safe wrapper that trusts what it is
given, all leave the risk and remove the warning.

`scripts/unsafe-count.py [crate...]` counts the sites -- blocks,
`unsafe fn`, `unsafe impl` -- for the layers and `kcore`, or for the crates
it is given. A change that raises a layer's or a driver's number should be
able to say why.

## The shapes that used to need `unsafe`, and the type each has now

- **A lock owns its data**: `Mutex<T>`, `SpinLock<T>`, `IrqSpinLock<T>`,
  `PreemptSpinLock<T>`, `TryLock<T>` -- never a bare lock beside an
  `UnsafeCell`. A lock that guards nothing is `Lock<()>`. Guards are values:
  hold two, return one from a function (`Tcp::take_fresh`) -- but not to
  another task, as none but a `TryLock`'s is `Send`. A `Mutex`'s, a
  `PreemptSpinLock`'s and a `TryLock`'s are dropped in any order; a
  `SpinLock`'s and an `IrqSpinLock`'s, which put back the interrupt flag as
  each found it, innermost first -- the outer one released first would turn
  interrupts on under the inner, and the inner's release panics on finding
  them so.
- **What waits when dropped** -- a `UdpListener` (for the receive path), a
  `TaskHandle` (for the task), an interrupt handle -- sits in its own
  `Lock<Option<..>>`: `take()` it under the lock, drop it after. Dropped
  under the lock its wait needs, it is a deadlock.
- **The one of something** is a `Once`/`OnceBox` static, not an `AtomicPtr`
  and a `&*ptr`.
- **Per-CPU state** is `PerCpu<LocalCounter…>` for numbers and `CpuLocal<T>`
  for anything exclusive -- never an `UnsafeCell<[T; MAX_CPUS]>` indexed by
  `cpu::id()`, which is a data race the moment a task migrates between the
  index and the access. A `with` is three calls into the kernel --
  interrupts off, which CPU this is, interrupts back on -- so a hot path
  keeps what it needs of its CPU in one `CpuLocal` and takes it once: the
  hypervisor's entry had three, one a table, and they cost every exit on the
  EX44 400 ns of its 2.2 µs (`Entries` in `hypervisor/hvarch/src/x86.rs` is the one
  now).
- **What one receive lane touches** is an `RxOwned<T>`, reached with the
  `&mut RxContext` the lane makes once and lends down. Each lane has its own
  value: a driver's receive ring, and the replies a listener gathers during a
  batch. Calls on one lane are serial; different lanes run concurrently. A
  service's `UdpHandler` is lent each frame as a `Lent` (`net::nic`); a
  module's is the same shape across the C ABI (`kcore::net`), told when a
  receive batch ends too, and gathers its replies in a `TxBatch`.
- **An on-disk or on-wire structure** goes through `kcore::pod`:
  `unsafe impl Pod` said once, of a `#[repr(C)]` structure of integers with
  no padding, and then `read`/`write`/`zeroed` are safe -- bounds-checked
  and unaligned.
- **A handle from outside is looked up, not dereferenced**: a net device, a
  TCP connection, a block device and an open file are each a slot of a table
  that lives as long as the kernel (`DEVICES.by_handle`, `TCP.by_handle`,
  block `device()`, `vfs::Handle`), so a word that is not one is `None`
  rather than undefined behaviour, and the functions taking them need not be
  `unsafe`.
- **A graph is an arena and ids**, not raw pointers: `fs::vnode::Tree` hands
  out `NodeId`s -- a slot and a generation -- so a stale one finds nothing.
  Open files are the same shape.
- **A seam between two pieces of Rust is a trait** or a `&mut dyn`
  (`vfs::FileSystem`, `http::Sink`, `UdpHandler`, `tls::Transport`,
  `BlockDriver`, `NetDriver`), not an `extern "C" fn(ctx: *mut u8, …)`
  table. An export that trusts a pointer is `unsafe extern "C" fn` with a
  `# Safety` section; one that takes only validated handles and plain values
  is a safe `extern "C" fn`; **an export nobody calls is deleted**, not kept
  for symmetry.
- **A callback is a function item over its target**:
  `register_for(.., target: &'static T, handler)`, the handler an
  `fn(&'static T)` named directly (`Nic::interrupt`), never a closure that
  captures. `kcore` checks at compile time that it has no bytes and stamps
  out the trampoline per handler type, so the context word *is* the target
  (`base/kcore/src/callback.rs`).
- **Device memory is cells, not `read_volatile` through a cast pointer**: a
  descriptor is a `#[repr(C)]` struct of `Volatile<u32>`
  (`unsafe impl Descriptor` says so once), a ring is
  a `DescriptorRing<D>` owned by the driver path that accesses it. The
  receive poll publishes its head status for diagnostics. Anything else in a
  `DmaBuffer` crosses through `load`/`store`/`bytes`. The barriers stay
  where they were: `dma_wmb` before the store that hands ownership over,
  `dma_rmb` after the check that takes it back and before the payload reads.
  `core::sync::atomic::fence` is not a substitute for either (the barrier
  rule in `CLAUDE.md` says why).

## What `kcore` has

| Module | What is in it |
|---|---|
| `consts` | `PAGE_SIZE`, `SECTOR_SIZE`, `KB`/`MB`/`GB`, `NS_PER_SEC`/`MS`/`US` |
| `klog` | `klog!(level, "fmt {}", arg)` -- a line of the kernel log; level 0 is always visible |
| `time` | `Duration`, `boot_time()`, `boot_time_ns()` (full resolution), `wall_clock_secs()`, `cycle_counter()` |
| `random` | `fill_random(&mut [u8])`, `random_u64()` -- the pool (`src/crates/base/random`) through the C ABI, for a layer as for a module: the seam a fuzzer stands in for. `hw_kind()`, `hw_random()`, `hw_random_seed()` -- the CPU's own instruction, which the pool takes as a source |
| `sync` | **Locks own what they guard**: `Mutex<T>` (sleeps), `SpinLock<T>` (the kernel's), `IrqSpinLock<T>` and `PreemptSpinLock<T>` (const-constructible, for statics; the first also `try_lock`), `TryLock<T>` (never waited for; the holder may sleep). `lock()` gives a guard that derefs to the data. `WaitGroup`, `Event` (one waiter blocks, anyone signals — hard IRQ included; a blocked waiter's CPU gets an IPI) |
| `events` | **for a module.** `SharedEvent` — one event for a task that waits for several things: a mailbox (`ipc::Mailbox::new_on`), a device's queue (`block::Disk::into_queue_on`) and an image's (`fs::Image::into_queue_on`) made on it signal it, and the kernel holds it for each of them, so it may be dropped first and is never signalled once freed; `wait_for`/`poll` (one task at a time: a second, or a receive waiting on a mailbox made on it, refused), `signal` from anywhere. A handle of the `events` crate's table, looked up on every call. The image uses `events::SharedEvent` itself, an `Arc` ([docs/ipc.md](ipc.md#one-event-to-wait-on)) |
| `once` | `Once<T>` (set once by boot or a `setup`, read from anywhere) and `OnceBox<T>` (made on first use; racing makers get the same one) |
| `percpu` | `PerCpu<T>` + `LocalCounter` (statistics any CPU may read, added to with no bus lock), `CpuLocal<T>` (state only its own CPU touches, reached with interrupts off through `with`; `OnceBox<T>` for large values allocated independently on the heap) |
| `ring` | `LocklessRing` — a bounded MPMC queue of words on the heap, Vyukov's: one CAS an operation, atomics only (no `unsafe`), safe from any context, never waiting -- a push to a full ring and a pop from an empty one fail at once |
| `static_ring` | `StaticRing<N>` (the same, in static storage) and `Mailbox<T, N>` (fixed-shape messages written and read in place, from any context, no allocation) |
| `task` | `spawn`, `spawn_for(name, &'static T, fn(&'static T))` (a service's task over its one instance — no raw context), `spawn_with(name, ctx, fn(C))` and `spawn_on_with(name, cpus, ..)` for a task that owns what it starts from — a module's, holding an `Arc` of its state, since nothing of a module lives for good — and the raw `spawn_with_ctx`, which sshd and blkload still use (each takes the name `ps` and `top` show), `TaskHandle` (`id`, `detach` to release the caller's reference to a permanent worker without joining), `sleep`, `yield_to_runnable`, `current_id` (is this call from one of my own tasks?) |
| `cpu` | `id`, `count`, `online_mask`, `run_on` (IPI) and `run_on_with(cpu, &arg, f)` (the same, the context a borrowed value rather than a word to cast -- sound because the call waits for the handler), `synchronize` (returns once every interrupt handler running at the call has returned), `with_interrupts_off(\|cpu\| ..)` (the scoped `irq_save`/`irq_restore`: a check of this CPU's state and the step that relies on it, with nothing in between) |
| `msix` | `MsixTable`, `MsixInterrupt::register_for(table, index, &'static T, handler)` (32 slots, shared by every Rust driver) |
| `interrupt` | `LegacyInterrupt::register_level_for(dev, &'static T, handler)` / `register_irq_for(irq, …)` (INTx, 8 slots) |
| `softirq` | `raise`, `raise_mask` (several types at once: one wake and one kick of the softirq task), `register_for(type, &'static T, handler)` (`TYPE_NET_RX`, `TYPE_BLK_IO`, …): false, nothing changed, for a type that has a handler already -- a type has one, published whole, for good. There is no unregister, which makes a module that registers one permanent |
| `timer` | `Timer::start_for(period, &'static T, handler)` (periodic, 8 slots, run in the boot CPU's tick -- its own timer's interrupt, the tick's IPI where it has no per-CPU timer -- the period rounded up to the 10 ms tick) |
| `pci` | device scan, config r/w, BARs (`get_bar`, `get_bar64`) |
| `io` | `MmioRegion` (8/16/32/64-bit, `window(offset)` for a register block inside it), `Port<T>` |
| `dma` | `DmaBuffer` (contiguous; `bytes`/`bytes_mut`, and `load`/`store` of a `Pod` at an offset — volatile, aligned and bounds-checked; `as_pod`/`as_pod_mut`, the whole buffer as one `Pod` structure the hardware touches only inside an instruction the owner executes, an SVM VMCB), `PhysMapping`, `virt_to_phys`; for a descriptor ring, `Volatile<T>` cells, `unsafe trait Descriptor` and `DmaBuffer::leak_ring::<D>(count) -> Option<(DescriptorRing<D>, u64)>` |
| `frame` | `Frame` — a page of RAM handed out by its address and mapped nowhere, read and written a copy at a time through the CPU's own slot of the window (what a guest's memory is made of); `Run` — frames owned together and shared, and `Run::map(first, count)` → `Mapped`, up to four of them mapped together for as long as it lives, a share of the run held so that none is freed under it: `load`/`store` of a `Pod` at a checked, aligned offset, volatile, and `load_u16`/`store_u16` with acquire and release (a device's rings) |
| `barrier` | `dma_wmb`, `dma_rmb` (`dmb oshst`/`oshld` on arm64) |
| `simd` | `Section::begin()` lends the registers for a short non-preemptible operation. Use the scalar fallback if it returns `None`. `features()` reports the common section instruction set. `guest` tracks the cached vCPU. |
| `task::spawn_with_simd` | `(name, profile, mask, ctx, entry)` returns a task handle or `SimdError::{Unsupported, NoCpu, NoMemory}`. The entry receives `(&SimdWorker, ctx)`. Its capability is neither Send nor Sync and survives preemption with the worker. `dot` consumes two rows of sixteen signed words with wrapping accumulation. `matmul` uses AMX for a signed 16×64 by 64×16 product with the right matrix grouped in fours. Callers must check the return value. Rebuild modules with the kernel after changing the FFI. |
| `pod` | `unsafe trait Pod`, then `pod::read`/`write`/`zeroed`: how an on-disk or on-wire structure is read out of a buffer; `bytes_of`/`bytes_of_mut`, a value as the bytes it is |
| `trace` | The kernel's tracepoints from Rust, the image's and a module's: `on::<E>()` -- two loads and a branch, the flags' address asked once a copy of kcore -- and `emit(&E)` into the CPU's ring by the kernel's own `emit()`, from any context. A payload is declared with its event in `trace/events.rs` (`events!`: `Id`, the `#[repr(C)]` struct with no padding, the event it records), so that none can be emitted as another's; its description -- name, group, fields, how each prints -- is the kernel's (`kernel/tracepoint.cpp`), and every boot holds each payload to it field by field (`check`). [Tracepoints](tracing.md#tracepoints-from-rust) |
| `cmd` | `Command::register` — a shell command whose handler writes to an `Output`, and can read what is typed at it while it runs (`Output::read_input`: only an SSH session has anyone typing); unregistered on drop, after any running call returns. `dispatch` — run a command line as the console would, its output handed to a closure as it is printed; `dispatch_session` — the same with a `Session` that is also where typing comes from |
| `block` | **for a module.** `Disk` — an existing disk or partition by name: synchronous `read`/`flush`, `partitions`; asynchronous `submit(&BlockIo, kick)` of a read/`kick` straight to physical memory, the completion callback from interrupt context (`can_submit`: NVMe and its partitions); `claim` → `DiskClaim`, refused while a mount, the disk log or another writer holds the device or one overlapping it -- `claim_as(holder)` naming who holds it, `holder` and `in_the_way` asking without taking. Only a claim writes: `DiskClaim`'s `write`, `discard` and `submit` of a write or a flush, the ABI taking the claim's word and finding the device from the live claim (`kernel_blockdev_write`, `kernel_blockdev_discard`, `kernel_blockdev_submit_claimed`; `kernel_blockdev_submit` takes reads alone), so nothing writes a partition a filesystem has mounted; `count`/`at`/`find_ident` and `ident`, `kind`, `parent`, `overlaps` -- a device found by the id a vm.toml keeps (a partition's GUID, a disk's serial); `can_discard` (the discard is the claim's); `into_queue(write, holder, buffers, bytes)` → `DiskQueue`, the device claimed and served through the block layer's queue with the calls `fs::ImageQueue` has -- `lend` a buffer, `start` a request on it -- `start_flush` a flush of the device's write cache, reaped as a write is --, `kick`, `reap`, `wait`/`poll`/`wake`, `flush`, `discard` -- so a module reaches a device asynchronously with no `unsafe` of its own (the buffers' states are `kcore::lent`'s, shared with the image's queue); `into_queue_on(&SharedEvent, ..)` the same, its completions and wakes signalling a task's event too. The image uses the `block` crate itself: `block::Disk`, the same shape with no ABI in between, plus `count`/`at`, `name`/`parent`/`handle` and `claim_as` |
| `net` | **for a module.** `Nic` — an existing device by name: `ip`, `mac`; `listen(port, Arc<H>)` → `UdpListener`, which owns its `UdpHandler` until it is dropped — `on_frame(Lent, &mut RxContext)` for each datagram, `on_batch_end(&mut RxContext)` when a receive batch ends, `RxOwned<T>` for what only those two touch, `TxBatch<N>` for the frames that go to the NIC together; `resolve(ip)` (the Ethernet address a frame to `ip` goes to: route, then ARP; sleeps), `tx_room` (how much the transmit queue will take), `transmit`; `NetFrame` (`alloc_tx` -- at most 2048 bytes, one run of physical memory, its room zeroed and the frame held to it: the pool gives frames back as their last user left them -- `data_mut`, `data_raw_mut`, `data_phys`, `set_len`); `rx_stats` (whether the receive path is keeping up); `nat()` → `Nat`, NAT from the device out through the default route's for as long as the guard lives, and `dns_server` (the one nos was given). A frame is an owned value from the moment a listener keeps one (`Lent::retain`) to the moment it goes to the NIC: no module sees the word the kernel knows it by. And for the net layer, what the kernel command line said (`dhcp_off`, `dns_on`, `netconsole_params`) and `replay_kernel_log`. The image uses the `net` crate itself: `net::Nic`, `net::Frame`, typed `UdpHandler` listeners |
| `tcp` | **for a module.** `TcpListener::bind(&Nic, port, backlog)` → `accept(timeout)` → `TcpStream` (`send_all`, `send` with a timeout, `recv`, `peer`), each closed on drop; a listener's drop resets what it never accepted. `bind_allowed` answers the networks it is given alone -- to anyone else the port is not there at all, no SYN-ACK and no reset -- and `set_allowed` changes them; `TcpStream::connect_bulk` asks for bulk buffers, and `set_rto_floor` gives a link to another nos host its own floor for its retransmission timeout, 20 ms where every other connection has 200; `waker()` is what another task ends a `recv` early with -- a task that waits on its connection and on a queue of its own |
| `http` | **for a module.** `fetch(url, path, progress) -> Result<u64, Error>` — what a URL answers with, by HTTP or HTTPS, in a new file, through the image's own client (`wget`'s: TLS, redirects, the bulk receive window a module's `TcpStream` is not given), `progress(got, total)` called as it comes -- false from it ends the fetch -- and nothing printed of its own; only a 2xx answer, never over a file, and no file when it fails, with why (`http::Error`: no such host, TLS refused, a status, cut short, the filesystem full) |
| `ipc` | **for a module.** `Mailbox::new(Limits)` / `new_on(Limits, &SharedEvent)`: `register` a name under the module's namespace, `send`/`send_to`/`reply`, their shared variants passing `SharedBuffer` without a payload copy, `recv` (a message it has no room for in one heap block dropped and said -- `recv_pieces` takes any, `recv_shared` takes the channel's buffers), `call` (a request and its answer, monitored), `monitor`/`demonitor`, `wake`; `lookup`, `list`. The message channel ([docs/ipc.md](ipc.md)) |
| `mgmt` | **for a module.** `Provider::register(name, methods, descriptor, handler)` → a provider on the management bus, taken off on drop, its handler given a `Call` (`reply`, `json`, `progress`, `note`, `cancelled`); and the caller's side: `call`, `kind`, `providers`, `describe`, `job_start`, `job`, `jobs`, `job_cancel` ([docs/mgmt.md](mgmt.md)) |
| `system` | **for a module.** What the host is: `tasks`, `modules`, `memory`, `cpu_idle_ns`, `cpu_model`, `version`, `revision`, the log (`log_since`, `records`, `log_next_seq`, `log_lost`, `log_level`, `set_log_level`), `set_nice`, `load_module`/`unload_module`, `power_off`, `reboot` |
| `vnic` | **for a module.** A virtual NIC in the kernel's stack, made the first time it is opened by name (`Vnic::open`): what the stack sends out of it goes to a `VnicSink` the module attaches, what the module hands in (`receive`) arrives as received. The hypervisor's `hv0` |
| `fs` | **for a module.** `read(path, max)`, `write(path, data)` (replaces, then syncs), `create` (never over a file: Busy when there is one, IoError and no file for anything else), `create_dir`, `append`, `rename`, `remove`, `size`, `space` (a filesystem's room), `list(path)` (at most 4096 entries, said) — its configuration files; `read_at(path, ..)` — a file too large to read whole, a guest's kernel; `File` — a file held open: `read_at`, `write_at` (within the file's size, never growing it), `set_len` (cut or grown, with a hole where the filesystem has them; open for writing only), `sync` (the file's filesystem) and `identity` (which file it is, under any name); `Image` — a file held as a guest's disk: reads and writes off the VFS's lock, `extent`, `discard`, `write_zeroes`, and `into_queue[_on]` → `ImageQueue`, its requests asynchronous through buffers the kernel keeps (`lend`, `start`, `reap`, `wait`). Every handle looked up by the kernel on every call, the file closed on drop and unremovable while open. The image opens files through the `fs` crate itself: `fs::vfs::Open::new(fs::vfs_instance()?, path, flags)` |
| `logs` | **for a module.** A file log under `/logs` ([File logs](logs.md)): `Log::new(name)` / `with_limits(name, file, total)` in a `static`, a line written with `flog!(LOG, "fmt {}", arg)` -- formatted into `LineBuf` on the stack and queued, from anywhere, nothing waited for -- its handle opened at the first line and kept; a name the kernel refuses has its lines go to the kernel log. `flog!` takes the image's `fs::logs::Log` as well, which the image's crates write through directly |

## Command tasks

The console and boot script enter through `Cmd::dispatch`. The UDP shell
uses `kcore::cmd::dispatch`. Both start the worker from the kernel so
that even a module's stop hook can run a command while new tasks in the
departing module are refused. SSH uses `cmd::run_session` and scripts use
`cmd::dispatch_session`. The handler lookup (`Cmd::execute`) runs once on
the worker for every command, including `ssh` and `script`.

A command can use `stdio::request` to lend a request and a bounded
reply buffer to the parent. The ABI carries byte slices, an exit status
and the number of bytes written. `Io::request` defaults to no service.
A script explicitly relays the request to its own parent. Only the
originating SSH session has the connection and agent. It accepts a
pinned command or a host-key probe. A service failure bypasses an
`if run` condition. An explicit [status check](nosh.md#explicit-cleanup)
after the command can handle either a service error or a remote status.

The C++ entry point is `Task::run_stdio` in `kernel/task_stdio.cpp`.
It installs an optional `TaskStdio` before the scheduler sees the task.
The parent implements `TaskSession`. The child can use
`Task::get_current_task()->stdio()` to get its own printer and call
`read_input`, `write_stdout` and `write_stderr`. The pointer is null on
a regular background task. Only the child uses that end, and only from
task context. Direct stream access can block. Command handlers holding
a spinlock use the printer's buffered output. It records which bytes
belong to stderr so a stream change never requires sending under the
lock. Interrupt handlers must queue work for a task before using stdio.

For a Rust task with input and output use `kcore::task::stdio::run`. Give it
a context, an entry function returning `u32` and an implementation of
`stdio::Io`. The child receives `&mut Channels` and can read and write
bytes using the same trait. Any helper on that task can call
`stdio::stdin`, `stdio::stdout` and `stdio::stderr` directly. Only the
parent touches the terminal. It receives diagnostics through
`Io::write_error`, which defaults to `write`. Command handlers can
send a diagnostic with `Output::write_error`. Setting an exit code
does not redirect earlier output.

The task holds up to 4 KiB of input. The output queue holds eight 2 KiB
chunks, tagged by stream to preserve order when streams are combined.
The parent only asks for as many input bytes as the child requested.
It handles terminal resizes and drains output while the task runs.
A timeout of zero asks the session once for queued input or EOF.
The deadline limits how long the session should wait for input. A
callback that has already started must return before the child can
leave the read. This keeps a byte taken at the deadline from being
lost. EOF ends subsequent reads.
Disconnecting wakes a blocked writer and reader. The parent drains any
final output before joining. Tasks without I/O allocate no channels.
A server can check `stdio::in_chain(id)` before joining a task. It
recognizes the calling task and all synchronous stdio parents, including
the session waiting for a nested command.

A task succeeds by default. Rust code can call `task::set_exit_code`
or a command can use `out.set_status(code)`. C++ commands use
`Cmd::set_status(code)`. Set the failure code on the branch that
detects the error. Never infer it from printed diagnostics. A command
that delegates work to a child task must propagate its result after
joining it. The task publishes its code on exit.
`Task::wait()` and `TaskHandle::wait()` return it, including on repeated
waits. `TaskHandle::join()` also releases the caller's reference.
See [nosh status checks](nosh.md#conditions-and-exit) for what the caller sees.

## Writing a driver

The traits' own comments (`layers/block/src/table.rs`, `layers/net/src/device.rs`,
`base/random/src/lib.rs`) are the contract, and the smallest real driver of
each kind is the example: `drivers/block/virtio_blk` (block; `drivers/block/nvme` for
the asynchronous path), `drivers/net/r8168` (a NIC), `drivers/rng/virtio_rng` (an
entropy source).

**The device lives for good.** It is `Box::leak`ed, so it is `&'static`:
what the interrupt is pointed at and what the layer's table keeps, as a
trait object -- no ops table, no `ctx`. Shutdown is `quiesce(&self)`, not a
`Drop`: the register writes that stop the hardware, then the interrupt
handles. Nothing is freed -- the device, its rings and its BAR mapping stay,
because the tables that point at them do.

**Interrupts.** `MsixInterrupt::register_for(&table, index, dev,
Dev::interrupt)`, or `LegacyInterrupt::register_level_for(pci_dev, dev,
Dev::interrupt)`, where the line may be shared, so the handler says by its
own status register whether the interrupt was its. The handler runs in IRQ
context -- no sleeping, no allocating -- and may run on two CPUs at once
when its vector moves, so of the device it touches registers, atomics and
IRQ-safe locks. The handle unregisters on drop: keep it in a lock inside the
device, and have `quiesce` take it out and drop it after the lock.

**A block driver** depends on the `block` crate, implements
`block::BlockDriver` and calls `block::register_driver(name, dev)`. Calls
arrive from any task on any CPU, several at once: what one needs exclusively
sits behind a lock in the device. A buffer is whole sectors and never empty,
and the device may DMA straight into it.
`fn is_async(&self) -> bool { true }` adds `submit`/`kick` -- true only
where a completion reaches its caller with nobody waiting: virtio-blk says
so once its interrupt is in place, its polled path being a waiting
caller's.
`write_pieces`/`read_pieces` take a batch -- pieces of one `DmaBuffer`, each
a page of it or the start of one (`block::Piece`), the table having checked
every one -- and by default do them one after another through `write` and
`read`. A driver that can have several in flight overrides them, as NVMe and
virtio-blk do: on the waiters its one-I/O path already has, which live as
long as the device, so no completion can outlive what it touches -- and it
returns only once every piece is done or refused, the buffer being the
caller's again only then.

**A NIC** depends on the `net` crate and implements `net::NetDriver` with
its rings as `type Tx` / `type Rx`.

- The rings stay the init function's until `net::register(name, mac, dev,
  tx_ring, rx_ring)` hands them over, which comes last, because from there
  on the driver is called. Several receive queues use `net::register_lanes`
  with up to four `Rx` values and one `Tx`; several of both use
  `net::register_queues` with up to four of each. A flow stays on one TX lane.
  If registration refuses, it leaks the rings rather than dropping them --
  the hardware is running on them -- and the driver quiesces.
- Each transmit ring then lives *inside* its lane's transmit lock, next to
  the queue it drains. Each receive ring lives behind its own lane's
  `RxContext`: `flush_tx` and `process_rx` are lent them as `&mut`, nothing
  else can reach them, and the interrupt handler gets registers and atomics
  and no more. One lane is serial; different lanes are concurrent. What a
  state dump needs of a ring the poll publishes in atomics.
- A frame from `TxQueue::dequeue()` holds the DMA buffer the hardware is
  about to read: keep it in the ring's `Vec<Option<Frame>>` shadow until the
  hardware is done, then hand it to `stack.done(frame)` -- the only way out
  of `flush_tx` a frame has. Never drop it there: that is a free with a
  spinlock held, and the net layer releases it off the lock instead.
  A polling driver with frames still on the NIC calls `request_reap()`
  on the transmit queue before returning. This asks the next transmit
  softirq to call the driver even if the software queue has emptied.
  The driver must arrange the softirq and renew the request on each pass
  until the last frame completes.
- On receive, `Frame::alloc_rx(max)` gives a frame of `len() == 0`; post its
  `data_phys()`, and once the hardware has filled it `set_len(received)` and
  hand it up with `RxQueue::enqueue`, or gather a `FrameQueue` and `deliver`
  it under one lock.
- Consuming what the device wrote needs a read barrier *after* the
  index/OWN check and before the payload reads: an address-independent
  pair of loads is not ordered by a control dependency on arm64. See
  `virtio::Queue::take_used`, whose comment spells it out, nvme `read_cqe`
  and r8168 `harvest`.

QEMU exercises `igb`, `e1000e` and all three models of `e1000`
([Tests and gates](testing.md#the-hardware-nic-drivers)).
The two Intel families in the `e1000e` crate share the same descriptor rings.
`r8168` and `r8125` have no emulation at all, so keep their register
sequences as they are.
